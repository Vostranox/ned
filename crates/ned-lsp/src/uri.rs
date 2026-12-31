// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Canonicalize local `file:` URIs so server locations match open documents.
//! Keep other URIs as the server wrote them.
//! Use `ned_platform::file_uri` because `lsp_types::Uri` leaves paths percent-encoded.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use ned_base::{ErrorKind, Kinded};
use ned_platform::file_uri;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Uri(Arc<str>);

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UriError {
    #[error("not an absolute path: {}", .0.display())]
    Relative(PathBuf),
    #[error("not a URI: {0}")]
    Invalid(String),
}

impl Kinded for UriError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

impl Uri {
    /// Percent-encode path bytes so even non-UTF-8 paths have URIs.
    pub fn from_file_path(path: &Path) -> Result<Uri, UriError> {
        file_uri::from_path(path)
            .map(|uri| Uri(Arc::from(uri)))
            .ok_or_else(|| UriError::Relative(path.to_path_buf()))
    }

    /// Accept mixed-case schemes, `localhost` and unescaped characters in local file URIs.
    pub fn parse(text: &str) -> Result<Uri, UriError> {
        if is_canonical_file(text) {
            return Ok(Uri(Arc::from(text)));
        }
        if let Some(uri) = file_uri::to_path(text).and_then(|path| Uri::from_file_path(&path).ok()) {
            return Ok(uri);
        }
        match lsp_types::Uri::from_str(text) {
            Ok(_) => Ok(Uri(Arc::from(text))),
            Err(_) => Err(UriError::Invalid(text.to_owned())),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn scheme(&self) -> &str {
        self.0.split_once(':').map_or("", |(scheme, _)| scheme)
    }

    /// Whether the URI has the `file` scheme, including URIs with a remote host.
    pub fn is_file(&self) -> bool {
        self.scheme().eq_ignore_ascii_case("file")
    }

    /// The decoded path of a `file:` URI, including shares on Windows. Returns `None` for other schemes,
    /// remote hosts on Unix and paths that are not UTF-8.
    pub fn to_file_path(&self) -> Option<PathBuf> {
        file_uri::to_path(&self.0)
    }

    #[expect(
        clippy::expect_used,
        reason = "a Uri holds valid URI text: from_file_path encodes every byte that could break one, \
                  and parse checks every other URI with fluent-uri, which lsp-types parses with"
    )]
    pub fn to_lsp(&self) -> lsp_types::Uri {
        lsp_types::Uri::from_str(&self.0).expect("a Uri holds a valid URI")
    }
}

impl From<&lsp_types::Uri> for Uri {
    fn from(uri: &lsp_types::Uri) -> Self {
        Uri::parse(uri.as_str()).unwrap_or_else(|_| Uri(Arc::from(uri.as_str())))
    }
}

impl FromStr for Uri {
    type Err = UriError;

    fn from_str(text: &str) -> Result<Self, UriError> {
        Uri::parse(text)
    }
}

impl fmt::Display for Uri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for Uri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Uri({:?})", &*self.0)
    }
}

impl Serialize for Uri {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Uri {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        Uri::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// Skip the path round trip only if [`Uri::from_file_path`] would reproduce `text` exactly.
fn is_canonical_file(text: &str) -> bool {
    let Some(path) = text.strip_prefix("file:///") else {
        return false;
    };
    let unreserved = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/');
    path.is_empty()
        || (path.bytes().all(unreserved)
            && path.split('/').all(|segment| !matches!(segment, "" | "." | "..")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(path: &str) -> Uri {
        Uri::from_file_path(Path::new(path)).unwrap()
    }

    #[test]
    fn every_encoded_path_is_a_uri_lsp_types_accepts() {
        for path in [
            "/tmp/a b.rs",
            "/d/[x]/{y}/\"q\"/`b`",
            "/naïve/日本語/😀",
            "/%41/%%/x%",
        ] {
            let ours = uri(path);
            let theirs = ours.to_lsp();
            assert_eq!(theirs.as_str(), ours.as_str());
            assert_eq!(Uri::from(&theirs), ours);
            assert_eq!(ours.to_file_path(), Some(PathBuf::from(path)));
        }
    }

    #[test]
    fn file_uris_read_leniently_into_one_spelling() {
        let canonical = uri("/tmp/a b.rs");
        for spelling in [
            "file:///tmp/a b.rs",
            "file:///tmp/a%20b.rs",
            "FILE:///tmp/a%20b.rs",
            "file://localhost/tmp/a%20b.rs",
            "file:/tmp/a%20b.rs",
            "file:///tmp/a%20b.rs#L3",
        ] {
            assert_eq!(Uri::parse(spelling).unwrap(), canonical, "{spelling}");
        }
        assert_eq!(
            Uri::parse("file:///tmp/%c3%a9").unwrap().as_str(),
            "file:///tmp/%C3%A9"
        );
    }

    #[test]
    fn server_locations_on_windows_shares_match_the_open_document() {
        let server = lsp_types::Uri::from_str("file://server/share/project/main.rs").unwrap();
        let location = Uri::from(&server);
        if ned_platform::RUNNING_ON_WINDOWS {
            let path = "//server/share/project/main.rs";
            assert_eq!(uri(path).to_lsp().as_str(), server.as_str());
            assert_eq!(location, uri(path));
            assert_eq!(location, uri(r"\\?\UNC\server\share\project\main.rs"));
            assert_eq!(location.to_file_path().as_deref(), Some(Path::new(path)));
        } else {
            assert_eq!(location.to_file_path(), None);
        }
    }
}
