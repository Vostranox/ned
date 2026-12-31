// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Stage large cross-host transfers a block at a time. A move keeps the original
//! name available until the verified destination and its directory are synced.

use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::path::Path;
use std::sync::Arc;

use ned_base::CancelToken;
use tokio::io::AsyncWriteExt as _;

use super::{
    Bytes, Copied, FileKind, Moved, READ_AT, RemoteMove, Routed, Stat, TRANSFER_CHUNK, Transfer, Vfs,
    finish_local_move, host_join, host_path_of_bytes, is_remote, or_cancelled, unstaged,
};
use crate::fs::{FileHasher, atomic, if_present, transfer};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Copy { overwrite: bool },
    Move,
}

impl Routed {
    pub(super) async fn copy_in_chunks(
        &self,
        from: &Path,
        to: &Path,
        entry: Stat,
        overwrite: bool,
        cancel: &CancelToken,
    ) -> io::Result<Copied> {
        let remote = async |path: &Path| -> io::Result<Option<RemoteMove>> {
            if !is_remote(path) {
                return Ok(None);
            }
            let target = self.remote.shared.target(path)?;
            let probe = target.conn.open().await?;
            Ok(Some(RemoteMove {
                path: target.name.host_path(&probe.home),
                name: target.name,
                conn: target.conn,
                probe,
                stamp: String::new(),
            }))
        };
        let transfer = Transfer {
            source: or_cancelled(cancel, remote(from)).await?,
            destination: or_cancelled(cancel, remote(to)).await?,
            entry,
            approved: None,
        };
        let stop = cancel.child();
        let _on_drop = crate::fs::local::CancelOnDrop(stop.clone());
        let (from, to, local) = (from.to_owned(), to.to_owned(), Arc::clone(&self.local));
        self.remote
            .shared
            .config
            .rt
            .spawn(async move {
                transfer
                    .in_chunks(local, &from, &to, Action::Copy { overwrite }, &stop)
                    .await
            })
            .await
            .map_err(io::Error::other)?
    }
}

struct Snapshot {
    storage: RemoteMove,
    folder: String,
}

impl Snapshot {
    async fn compare(&self, source: &RemoteMove, prefix: Option<u64>) -> io::Result<()> {
        let args = [OsStr::new(&self.folder), source.path.as_os_str()];
        let compare = match prefix {
            Some(len) => format!(r#"head -c {len} -- "$3" | cmp -s -"#),
            None => r#"cmp -s "$3""#.to_owned(),
        };
        let script = format!(r#"{compare} "${{1%/*}}/$2/new" || fail "source changed during transfer""#);
        self.storage.run_words(&script, &args, None, None).await.map(drop)
    }

    async fn discard(self, result: io::Result<Copied>) -> io::Result<Copied> {
        let copied = match result {
            Ok(copied) => copied,
            Err(err) => return Err(self.storage.discarded(&self.folder, err).await),
        };
        // Publication and any source deletion are final. A leftover must
        // not stop the caller from rebinding buffers to the new path.
        if let Err(err) = self.storage.discard(&self.folder).await {
            let place = self.storage.path.with_file_name(&self.folder);
            let name = self.storage.name.with_path(&place).to_path();
            tracing::warn!(target: "ned_platform", "could not remove the snapshot {}: {err}", name.display());
        }
        Ok(copied)
    }
}

impl RemoteMove {
    /// Read one open file into a private snapshot. Copies need no write
    /// access to the source directory. Moves keep the snapshot beside the
    /// original for the final comparison after claiming it.
    async fn snapshot(&self, len: u64, cancel: &CancelToken) -> io::Result<Snapshot> {
        if !self.probe.tools.cmp {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the host has no cmp to check the transfer",
            ));
        }
        let mut storage = self.clone();
        let check = if self.stamp.is_empty() {
            let tmp = or_cancelled(
                cancel,
                self.run(r#"printf "%s" "${TMPDIR:-/tmp}""#, &[], None, None),
            )
            .await?;
            storage.path = host_join(&host_path_of_bytes(&tmp), Path::new("source"));
            String::new()
        } else {
            format!(
                r#"row=$({}) && [ "$row" = "$4" ] || fail "source changed during move"; "#,
                self.probe.attributes.move_stamp()?
            )
        };
        let folder = storage.upload(Bytes::new(), cancel).await?;
        let script = format!(
            r#"file=$3; tmp=${{1%/*}}/$2/new; {check}head -c "$5" -- "$file" > "$tmp" && [ "$(nsize "$tmp")" = "$5" ]"#
        );
        let size = len.to_string();
        let args = [
            OsStr::new(&folder),
            self.path.as_os_str(),
            OsStr::new(&self.stamp),
            OsStr::new(&size),
        ];
        match or_cancelled(cancel, storage.run_words(&script, &args, None, None)).await {
            Ok(_) => Ok(Snapshot { storage, folder }),
            Err(err) => Err(storage.discarded(&folder, err).await),
        }
    }

    async fn block(&self, folder: &str, offset: u64, len: u64) -> io::Result<Bytes> {
        let script = format!(r#"set -- "${{1%/*}}/$2/new" 65536 "$3" "$4"; {READ_AT}"#);
        let skip = (offset / 65536).to_string();
        let count = len.div_ceil(65536).to_string();
        self.run(
            &script,
            &[folder, &skip, &count],
            None,
            Some(TRANSFER_CHUNK as usize + (64 << 10)),
        )
        .await
    }

    async fn append(&self, folder: &str, offset: u64, bytes: Bytes) -> io::Result<()> {
        const APPEND: &str = concat!(
            r#"tmp=${1%/*}/$2/new; [ "$(nsize "$tmp")" = "$3" ] && cat >> "$tmp" "#,
            r#"&& [ "$(nsize "$tmp")" = "$4" ]"#
        );
        let len = bytes.len() as u64;
        let start = offset.to_string();
        let end = (offset + len).to_string();
        let args = [folder, &start, &end];
        self.run(APPEND, &args, Some(bytes.clone()), None).await?;
        if self.block(folder, offset, len).await? != bytes {
            return Err(io::Error::other("the uploaded file differs from its source"));
        }
        Ok(())
    }

    async fn replace_copy(&self, folder: &str, mode: u32) -> io::Result<()> {
        const OVER: &str = concat!(
            r#"d=${1%/*}/$2; tmp=$d/new; "#,
            r#"if npresent "$1" && [ "$nk" = f ]; then nmode "$1" "$tmp"; else chmod -- "$3" "$tmp"; fi "#,
            r#"&& nsync "$tmp" && nmv "$tmp" "$1" && rmdir -- "$d" || exit 1; nsync "${1%/*}/" || :"#
        );
        let mode = format!("{:o}", mode & 0o777);
        match self.run(OVER, &[folder, &mode], None, None).await {
            Ok(_) => Ok(()),
            Err(err) => Err(self.discarded(folder, err).await),
        }
    }
}

impl Transfer {
    pub(super) async fn in_chunks(
        self,
        local: Arc<dyn Vfs>,
        from: &Path,
        to: &Path,
        action: Action,
        cancel: &CancelToken,
    ) -> io::Result<Copied> {
        let snapshot = match &self.source {
            Some(remote) => Some(remote.snapshot(self.entry.len, cancel).await?),
            None => None,
        };
        let result = async {
            let snapshot = snapshot.as_ref();
            let (hash, source_grew) = match &self.destination {
                Some(remote) => {
                    let folder = remote.upload(Bytes::new(), cancel).await?;
                    let output = Output::Host(remote, &folder);
                    let writing = self.send(&*local, from, snapshot, action, output);
                    let sent = match or_cancelled(cancel, writing).await {
                        Ok(sent) if !cancel.is_cancelled() => sent,
                        result => {
                            let err = result.err().unwrap_or_else(|| io::ErrorKind::Interrupted.into());
                            return Err(remote.discarded(&folder, err).await);
                        }
                    };
                    if action == (Action::Copy { overwrite: true }) {
                        remote.replace_copy(&folder, self.entry.mode).await?;
                    } else {
                        remote
                            .publish(&folder, self.entry.mode, action == Action::Move)
                            .await?;
                    }
                    sent
                }
                None => self.download(&*local, from, to, snapshot, action, cancel).await?,
            };
            if action == Action::Move {
                match snapshot {
                    Some(snapshot) => snapshot.storage.finish(None, &snapshot.folder).await?,
                    None => {
                        finish_local_move(&*local, from.to_owned(), self.entry.clone(), Moved::Hash(hash))
                            .await?
                    }
                }
            }
            Ok(Copied {
                bytes: self.entry.len,
                source_grew,
            })
        }
        .await;
        match snapshot {
            Some(snapshot) => snapshot.discard(result).await,
            None => result,
        }
    }

    fn unchanged(&self, now: &Stat) -> bool {
        now.kind == FileKind::File
            && now.len == self.entry.len
            && now.mtime == self.entry.mtime
            && now.entry_time == self.entry.entry_time
            && (self.entry.id.is_none() || now.id == self.entry.id)
    }

    async fn send(
        &self,
        local: &dyn Vfs,
        from: &Path,
        snapshot: Option<&Snapshot>,
        action: Action,
        mut out: Output<'_>,
    ) -> io::Result<(u128, bool)> {
        // An overwrite could replace the source itself under a different host name.
        let prefix = (action == (Action::Copy { overwrite: false }) && self.entry.id.is_some())
            .then_some(self.entry.len);
        // A remote snapshot fixes the bytes before the first block. For a local
        // upload, hash them first so a rewrite of the unread tail cannot pass.
        let mut initial = None;
        if let Some(len) = prefix {
            let now = if let Some(remote) = &self.source {
                remote.conn.stat(remote.name.clone()).await?
            } else {
                initial = Some(transfer::hash_up_to(local, from, len).await?);
                local.stat(from).await?
            };
            if !self.unchanged(&now) {
                return Err(io::Error::other("source changed during transfer"));
            }
        }
        let mut reader = match snapshot {
            None => Some(local.open_reader(from).await?),
            Some(_) => None,
        };
        let mut hash = FileHasher::new();
        let mut offset = 0;
        while offset < self.entry.len {
            let len = TRANSFER_CHUNK.min(self.entry.len - offset);
            let bytes = if let Some(mut file) = reader.take() {
                let (file, bytes) = tokio::task::spawn_blocking(move || {
                    let mut data = vec![0; len as usize];
                    file.read_exact(&mut data)?;
                    Ok::<_, io::Error>((file, Bytes::from(data)))
                })
                .await
                .map_err(io::Error::other)??;
                reader = Some(file);
                bytes
            } else {
                let staged = snapshot.ok_or(io::ErrorKind::InvalidInput)?;
                staged.storage.block(&staged.folder, offset, len).await?
            };
            if bytes.len() as u64 != len {
                return Err(io::Error::other("source changed during transfer"));
            }
            hash.update(&bytes);
            match &mut out {
                Output::Host(remote, folder) => remote.append(folder, offset, bytes).await?,
                Output::Local(file) => file.write_all(&bytes).await?,
            }
            offset += len;
        }
        // Recheck every byte sent, even with rounded timestamps. Only a copy
        // can leave newly appended bytes behind on the same file.
        let hash = hash.digest128();
        let now = if let (Some(staged), Some(remote)) = (snapshot, &self.source) {
            staged.compare(remote, prefix).await?;
            remote.conn.stat(remote.name.clone()).await?
        } else {
            if initial.is_some_and(|before| before != hash)
                || transfer::hash_up_to(local, from, prefix.unwrap_or(u64::MAX)).await? != hash
            {
                return Err(io::Error::other("source changed during transfer"));
            }
            local.stat(from).await?
        };
        let grew = prefix.is_some()
            && now.kind == FileKind::File
            && now.id == self.entry.id
            && now.len > self.entry.len;
        if !grew && !self.unchanged(&now) {
            return Err(io::Error::other("source changed during transfer"));
        }
        Ok((hash, grew))
    }

    async fn download(
        &self,
        local: &dyn Vfs,
        from: &Path,
        to: &Path,
        snapshot: Option<&Snapshot>,
        action: Action,
        cancel: &CancelToken,
    ) -> io::Result<(u128, bool)> {
        let replace = action == (Action::Copy { overwrite: true });
        let mode = if replace {
            if_present(local.lstat(to).await)?
                .filter(|old| old.kind == FileKind::File)
                .map(|old| old.mode)
        } else {
            self.approved.as_ref().map(|old| old.stat.mode)
        }
        .unwrap_or(self.entry.mode)
            & 0o777;
        let staged = atomic::temp_path(&atomic::parent_of(to)?, Path::new("incoming"))?;
        let path = staged.clone();
        // Keep the stage private until verification. Windows chooses its ACL at creation.
        let initial = if cfg!(unix) { 0o600 } else { mode };
        let file = tokio::task::spawn_blocking(move || atomic::create_new(&path, Some(initial)))
            .await
            .map_err(io::Error::other)??;
        let writing = async {
            let mut file = tokio::fs::File::from_std(file);
            let (hash, grew) = self
                .send(local, from, snapshot, action, Output::Local(&mut file))
                .await?;
            file.flush().await?;
            if transfer::content_hash(local, &staged).await? != hash {
                return Err(io::Error::other("the downloaded file differs from its source"));
            }
            local.set_permissions(&staged, mode).await?;
            let file = file.into_std().await;
            tokio::task::spawn_blocking(move || atomic::sync_to_disk(&file))
                .await
                .map_err(io::Error::other)??;
            Ok((hash, grew))
        };
        let sent = match or_cancelled(cancel, writing).await {
            Ok(sent) => sent,
            Err(err) => return Err(unstaged(local, &staged, err).await),
        };
        super::publish_staged(local, to, self.approved.as_ref(), staged, cancel, action).await?;
        Ok(sent)
    }
}

enum Output<'a> {
    Host(&'a RemoteMove, &'a str),
    Local(&'a mut tokio::fs::File),
}
