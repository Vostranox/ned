// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Whole-file JSON documents. Saves merge concurrent revisions under a sibling lock.
//! A newer version opens read-only with what this version understands.
//! A corrupt file is renamed aside on open or save. On save, this instance's value takes its place.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ned_base::ErrorKind;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde::ser::SerializeMap;
use serde_json::{Map, Value};

use crate::StoreError;
use crate::atomic::{ensure_parent, rename_aside, write_state};
use crate::lock::lock_sibling;
use crate::migrate::{check, keep_backup};

/// Object fields share the top level with the reserved keys `format`, `version`, `rev` and `writer`.
pub trait DocSchema: Serialize + DeserializeOwned + Default + Clone + Send + Sync + 'static {
    const FORMAT: &'static str;
    const VERSION: u32;
    /// Delay from the first unsaved change.
    const SAVE_DELAY: Duration = Duration::from_secs(1);

    fn merge(mine: Self, theirs: Self) -> Self;

    /// Runs under the writer's lock before merging or replacing a readable file, even at the
    /// revision we loaded. Only a save calls this, never an in-memory merge.
    /// An error aborts the save and leaves the file in place.
    fn before_replace(&self, _path: &Path, _saved: &Self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Reads a document of an older version: `v` is the file's object without its header fields.
    /// A failed migration marks the file unreadable, so opening it moves it aside.
    fn migrate(v: serde_json::Value, from: u32) -> Result<Self, StoreError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SaveOutcome {
    Written,
    Merged,
    ReadOnly,
}

const HEADER: [&str; 4] = ["format", "version", "rev", "writer"];

#[derive(Debug)]
pub struct Document<D: DocSchema> {
    path: PathBuf,
    value: D,
    rev: u64,
    read_only: bool,
    /// Keep the original version until the first save backs up the old file.
    migrated_from: Option<u32>,
    renamed_aside: Option<PathBuf>,
}

impl<D: DocSchema> Document<D> {
    /// Missing files start in memory. A newer schema falls back to the default if decoding fails.
    pub fn open(path: PathBuf) -> Result<Self, StoreError> {
        let mut doc = Self {
            path,
            value: D::default(),
            rev: 0,
            read_only: false,
            migrated_from: None,
            renamed_aside: None,
        };
        let mut disk = Self::read_disk(&doc.path)?;
        let _lock;
        if matches!(disk, OnDisk::Unreadable(_)) {
            // A saver may have repaired or replaced it since the first read.
            _lock = lock_sibling(&doc.path)?;
            disk = Self::read_disk(&doc.path)?;
        }
        match disk {
            OnDisk::Missing => {}
            OnDisk::Newer(value) => {
                doc.read_only = true;
                doc.value = value.unwrap_or_default();
            }
            OnDisk::Unreadable(reason) => doc.rename_unreadable(&reason)?,
            OnDisk::Read { value, rev, from } => {
                doc.value = value;
                doc.rev = rev;
                doc.migrated_from = from;
            }
        }
        Ok(doc)
    }

    pub fn get(&self) -> &D {
        &self.value
    }

    /// Run `f` under the writer's lock with the value on disk. Skip it if the lock is busy
    /// or the file is missing, unreadable or from a newer ned. Never repair the file.
    pub fn with_saved<R>(path: &Path, f: impl FnOnce(&D) -> R) -> Option<R> {
        let _lock = crate::lock::try_lock_sibling(path)?;
        let OnDisk::Read { value, .. } = Self::read_disk(path).ok()? else {
            return None;
        };
        Some(f(&value))
    }

    pub fn set(&mut self, value: D) {
        self.value = value;
    }

    /// The revision this instance read or wrote last (0: none yet).
    pub fn rev(&self) -> u64 {
        self.rev
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn renamed_aside(&self) -> Option<&Path> {
        self.renamed_aside.as_deref()
    }

    /// The lock spans the revision check and atomic write so another save cannot slip between them.
    pub fn save(&mut self) -> Result<SaveOutcome, StoreError> {
        if self.read_only {
            return Ok(SaveOutcome::ReadOnly);
        }
        // The sibling lock needs the directory even on the first save.
        ensure_parent(&self.path)?;
        let _lock = lock_sibling(&self.path)?;
        let mut outcome = SaveOutcome::Written;
        let mut disk_rev = 0;
        match Self::read_disk(&self.path)? {
            OnDisk::Missing => {}
            OnDisk::Newer(_) => {
                self.read_only = true;
                return Ok(SaveOutcome::ReadOnly);
            }
            OnDisk::Unreadable(reason) => self.rename_unreadable(&reason)?,
            OnDisk::Read { value, rev, from } => {
                self.value.before_replace(&self.path, &value)?;
                disk_rev = rev;
                if rev != self.rev {
                    self.value = D::merge(std::mem::take(&mut self.value), value);
                    outcome = SaveOutcome::Merged;
                }
                self.migrated_from = self.migrated_from.or(from);
            }
        }
        let rev = disk_rev
            .max(self.rev)
            .checked_add(1)
            .ok_or_else(|| StoreError::corrupt(&self.path, "document revision overflow"))?;
        if let Some(from) = self.migrated_from {
            keep_backup(&self.path, from)?;
            self.migrated_from = None;
        }
        write_state(&self.path, &render(&self.value, rev, &self.path)?)?;
        self.rev = rev;
        Ok(outcome)
    }

    fn rename_unreadable(&mut self, reason: &str) -> Result<(), StoreError> {
        let aside = rename_aside(&self.path, "corrupt")?;
        tracing::warn!(
            target: "ned_store",
            "{} is corrupt ({reason}); it is kept as {}",
            self.path.display(),
            aside.display()
        );
        self.renamed_aside = Some(aside);
        Ok(())
    }

    fn read_disk(path: &Path) -> Result<OnDisk<D>, StoreError> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(OnDisk::Missing),
            Err(err) => return Err(StoreError::io(path, &err)),
        };
        Ok(parse(&bytes, path))
    }
}

enum OnDisk<D> {
    Missing,
    Newer(Option<D>),
    Unreadable(String),
    Read { value: D, rev: u64, from: Option<u32> },
}

fn parse<D: DocSchema>(bytes: &[u8], path: &Path) -> OnDisk<D> {
    let mut map = match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(map)) => map,
        Ok(_) => return OnDisk::Unreadable("not a JSON object".to_owned()),
        Err(err) => return OnDisk::Unreadable(err.to_string()),
    };
    let format = map.remove("format");
    let version = map
        .remove("version")
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok());
    let rev = map.remove("rev").and_then(|v| v.as_u64()).unwrap_or(0);
    map.remove("writer");
    let (Some(Value::String(format)), Some(version)) = (format, version) else {
        return OnDisk::Unreadable("no format or version".to_owned());
    };
    let from = match check(path, &format, version, D::FORMAT, D::VERSION) {
        Ok(from) => from,
        // A newer version adds fields more often than it changes them: read what this one knows.
        Err(StoreError::NewerVersion { .. }) => return OnDisk::Newer(value_of(map).ok()),
        Err(err) => return OnDisk::Unreadable(err.to_string()),
    };
    let read = match from {
        Some(from) => D::migrate(Value::Object(map), from).map_err(|err| match err {
            StoreError::Corrupt { reason, .. } => reason,
            other => other.to_string(),
        }),
        None => value_of(map),
    };
    match read {
        Ok(value) => OnDisk::Read { value, rev, from },
        Err(reason) => OnDisk::Unreadable(reason),
    }
}

/// Non-object schemas are wrapped in `value`. An object may itself have that field.
fn value_of<D: DocSchema>(map: Map<String, Value>) -> Result<D, String> {
    let wrapped = map.len() == 1 && map.contains_key("value");
    match serde_json::from_value(Value::Object(map.clone())) {
        Ok(value) => Ok(value),
        Err(_) if wrapped => {
            serde_json::from_value(map.into_iter().next().map(|(_, v)| v).unwrap_or_default())
                .map_err(|err| err.to_string())
        }
        Err(err) => Err(err.to_string()),
    }
}

fn render<D: DocSchema>(value: &D, rev: u64, path: &Path) -> Result<Vec<u8>, StoreError> {
    let encoding = |err: &dyn std::fmt::Display| StoreError::Io {
        path: path.to_path_buf(),
        kind: ErrorKind::InvalidArgument,
        message: format!("cannot encode the document: {err}"),
    };
    let mut fields: Vec<(String, Value)> = vec![
        ("format".to_owned(), Value::from(D::FORMAT)),
        ("version".to_owned(), Value::from(D::VERSION)),
        ("rev".to_owned(), Value::from(rev)),
        (
            "writer".to_owned(),
            Value::from(format!(
                "ned {} pid {}",
                env!("CARGO_PKG_VERSION"),
                std::process::id()
            )),
        ),
    ];
    let mut value = serde_json::to_value(value).map_err(|err| encoding(&err))?;
    // Nested objects sorted too, whether or not serde_json keeps insertion order (its `preserve_order`
    // feature): a field holding a `HashMap` would otherwise be written in a different order each time.
    value.sort_all_objects();
    match value {
        Value::Object(map) => {
            if let Some(clash) = map.keys().find(|key| HEADER.contains(&key.as_str())) {
                return Err(encoding(&format!("the field `{clash}` is a header field")));
            }
            fields.extend(map);
        }
        other => fields.push(("value".to_owned(), other)),
    }
    let mut out = serde_json::to_vec_pretty(&Ordered(&fields)).map_err(|err| encoding(&err))?;
    out.push(b'\n');
    Ok(out)
}

/// Preserve the header order ahead of the alphabetically sorted schema fields.
struct Ordered<'a>(&'a [(String, Value)]);

impl Serialize for Ordered<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde::Deserialize;

    use super::*;

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    struct Names {
        names: BTreeSet<String>,
    }

    impl DocSchema for Names {
        const FORMAT: &'static str = "ned.test_names";
        const VERSION: u32 = 2;

        fn merge(mut mine: Self, theirs: Self) -> Self {
            mine.names.extend(theirs.names);
            mine
        }

        fn migrate(v: Value, from: u32) -> Result<Self, StoreError> {
            // Model another writer replacing an unreadable revision during the first parse.
            if let Some(path) = v.get("repair").and_then(Value::as_str) {
                let path = Path::new(path);
                write_state(path, &render(&names(&["repaired"]), 5, path)?)?;
            }
            let name = v.get("name").and_then(Value::as_str).filter(|_| from == 1);
            name.map(|name| Names {
                names: BTreeSet::from([name.to_owned()]),
            })
            .ok_or_else(|| StoreError::corrupt(Path::new(""), "not a version-1 document"))
        }
    }

    fn names(list: &[&str]) -> Names {
        Names {
            names: list.iter().map(|n| (*n).to_owned()).collect(),
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-document-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cleanup_reads_the_latest_value_and_holds_the_save_lock() {
        let dir = ned_platform::test_tools::Scratch::new("locked-document").unwrap();
        let path = dir.join("names.json");
        let mut writer = Document::<Names>::open(path.clone()).unwrap();
        writer.set(names(&["first"]));
        writer.save().unwrap();
        let cached = Document::<Names>::open(path.clone()).unwrap();
        writer.set(names(&["second"]));
        writer.save().unwrap();
        assert_eq!(cached.get(), &names(&["first"]));
        Document::<Names>::with_saved(&path, |saved| {
            assert_eq!(saved, &names(&["second"]));
            assert!(crate::lock::try_lock_sibling(&path).is_none());
        })
        .unwrap();
        let _writer = lock_sibling(&path).unwrap();
        assert!(Document::<Names>::with_saved(&path, |_| ()).is_none());
    }

    #[test]
    fn recovery_rechecks_corruption_before_moving_the_file_aside() {
        let dir = scratch("repair");
        let path = dir.join("names.json");
        let broken = serde_json::json!({"format": Names::FORMAT, "version": 1, "repair": path});
        fs::write(&path, broken.to_string()).unwrap();
        let doc = Document::<Names>::open(path.clone()).unwrap();
        assert_eq!(doc.get(), &names(&["repaired"]));
        assert!(doc.renamed_aside().is_none());
        assert!(path.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    /// Fields declared out of name order, at two levels.
    #[derive(Clone, Debug, Default, Serialize, Deserialize)]
    struct Unsorted {
        zebra: u8,
        apple: Inner,
    }

    #[derive(Clone, Debug, Default, Serialize, Deserialize)]
    struct Inner {
        b: u8,
        a: u8,
    }

    impl DocSchema for Unsorted {
        const FORMAT: &'static str = "ned.test_unsorted";
        const VERSION: u32 = 1;

        fn merge(mine: Self, _theirs: Self) -> Self {
            mine
        }

        fn migrate(_v: Value, _from: u32) -> Result<Self, StoreError> {
            Ok(Self::default())
        }
    }

    #[test]
    fn fields_are_written_sorted_by_name_at_every_level() {
        let text =
            String::from_utf8(render(&Unsorted::default(), 1, Path::new("unsorted.json")).unwrap()).unwrap();
        let at = |key: &str| {
            text.find(&format!("\"{key}\""))
                .unwrap_or_else(|| panic!("{key} in {text}"))
        };
        assert!(at("writer") < at("apple") && at("apple") < at("zebra"), "{text}");
        assert!(at("a") < at("b"), "{text}");
    }

    #[test]
    fn an_exhausted_revision_never_overwrites_the_document() {
        let dir = scratch("revision");
        let path = dir.join("names.json");
        let original = render(&names(&["original"]), u64::MAX, &path).unwrap();
        fs::write(&path, &original).unwrap();
        let mut doc = Document::<Names>::open(path.clone()).unwrap();
        doc.set(names(&["new"]));
        doc.save().unwrap_err();
        assert_eq!(fs::read(path).unwrap(), original);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_migration_waits_for_the_backup_name_to_reach_disk() {
        use ned_platform::test_tools::{Scratch, set_mode, unix_only};

        if !unix_only("a directory that allows writes but cannot be opened for reading") {
            return;
        }
        let dir = Scratch::new("migration-sync").unwrap();
        let path = dir.join("old.json");
        let old = r#"{"format": "ned.test_names", "version": 1, "rev": 4, "name": "x"}"#;
        fs::write(&path, old).unwrap();
        let mut doc = Document::<Names>::open(path.clone()).unwrap();
        set_mode(&dir, 0o300).unwrap();
        if fs::File::open(&*dir).is_err() {
            for _ in 0..2 {
                doc.save().unwrap_err();
                assert_eq!(fs::read_to_string(&path).unwrap(), old);
                assert_eq!(
                    fs::read_to_string(crate::migrate::backup_path(&path, 1)).unwrap(),
                    old
                );
            }
        }
        set_mode(&dir, 0o700).unwrap();
        assert_eq!(doc.save().unwrap(), SaveOutcome::Written);
        assert_ne!(fs::read_to_string(path).unwrap(), old);
    }
}
