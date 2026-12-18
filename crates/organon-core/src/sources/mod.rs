//! Change sources: places outside the local disk where files change.
//!
//! A [`ChangeSource`] lists what changed since an opaque cursor (a git commit,
//! a Drive page token, a Graph delta link) and fetches object bytes. The
//! [`SyncEngine`] applies those changes to a local mirror directory, which the
//! normal watcher and indexer then treat like any other workspace. Design,
//! per-provider notes and the roadmap: `docs/sources.md`.

use std::fmt;
use std::time::Duration;

pub mod config;
pub mod dropbox;
pub mod engine;
pub mod git;
pub mod http;
pub mod revisions;
pub mod s3;
mod state;
pub mod token;
pub mod webdav;

pub use config::{SourceConfig, SourceKind};
pub use engine::{SyncEngine, SyncOptions, SyncReport, SyncStatus};
pub use revisions::{mirrored_file, MirroredFile, SourceRevision};

/// One file as the source sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteObject {
    /// Stable identity inside the source: a Drive/OneDrive item id, an S3
    /// key, a WebDAV href or `oc:fileid`, a git path. A rename keeps the key
    /// where the provider has ids, so the mirrored file keeps its identity.
    pub key: String,
    /// Relative path under the mirror root, `/`-separated, no `..`.
    pub path: String,
    /// Content version: ETag, blob id, revision. Same version, same bytes.
    pub version: String,
    pub size: Option<u64>,
    /// Last modification, Unix seconds, when the source reports it.
    pub modified_at: Option<i64>,
    /// Source revision that produced this version (a git commit id), when
    /// the source reports it.
    pub revision: Option<String>,
    /// Who made that revision (a git commit author), when the source
    /// reports it.
    pub author: Option<String>,
}

/// A change reported by a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The object exists with this path and version (new, changed, or moved
    /// when the key was seen before at another path).
    Upsert(RemoteObject),
    /// The object moved and its key changed with it (path-keyed sources such
    /// as git or Dropbox).
    Rename {
        from_key: String,
        object: RemoteObject,
    },
    /// The object is gone.
    Delete { key: String },
    /// The object `key` is gone, and so is every object whose key starts
    /// with `key/`: a deleted entry of a path-keyed source that does not say
    /// whether it was a file or a folder (Dropbox).
    DeleteTree { key: String },
}

/// One page of changes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChangePage {
    pub changes: Vec<Change>,
    /// Cursor to pass next time; persisted after the last page of a sync.
    pub cursor: String,
    /// More pages follow; call again with `cursor`.
    pub has_more: bool,
    /// The pages list every object (a snapshot), not a delta. After the last
    /// page, mirrored objects that were not listed are deleted.
    pub snapshot: bool,
}

/// Why a source call failed. The engine retries, resets or stops on these.
#[derive(Debug)]
pub enum SourceError {
    /// Back off and retry (HTTP 429, Drive `userRateLimitExceeded`).
    RateLimited {
        retry_after: Option<Duration>,
    },
    /// The cursor is no longer valid (Graph 410, Dropbox `reset`); start a
    /// full listing.
    CursorExpired,
    /// Credentials missing or rejected; retrying will not help.
    Auth(String),
    /// `fetch`: the object no longer exists (deleted after it was listed).
    /// The engine drops it instead of failing the sync; a later listing
    /// reports the delete.
    Gone,
    Other(anyhow::Error),
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited { retry_after } => {
                write!(f, "rate limited (retry after {retry_after:?})")
            }
            Self::CursorExpired => write!(f, "change cursor expired"),
            Self::Auth(msg) => write!(f, "authentication failed: {msg}"),
            Self::Gone => write!(f, "object no longer exists"),
            Self::Other(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for SourceError {}

impl From<anyhow::Error> for SourceError {
    fn from(err: anyhow::Error) -> Self {
        Self::Other(err)
    }
}

impl From<std::io::Error> for SourceError {
    fn from(err: std::io::Error) -> Self {
        Self::Other(err.into())
    }
}

/// A place files change, read incrementally.
pub trait ChangeSource {
    /// Short stable name (the `[[sources]]` name in config).
    fn name(&self) -> &str;

    /// Changes after `cursor`; `None` asks for a full listing (snapshot).
    fn changes(&mut self, cursor: Option<&str>) -> Result<ChangePage, SourceError>;

    /// Bytes of `object` at its listed version.
    fn fetch(&mut self, object: &RemoteObject) -> Result<Vec<u8>, SourceError>;
}

/// `path` is safe to join under a mirror root: relative, no `..`, no empty
/// or `.` segments.
pub fn is_safe_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_paths_stay_under_the_mirror() {
        assert!(is_safe_relative_path("a/b.txt"));
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a//b",
            "./a",
            "a\\b",
        ] {
            assert!(!is_safe_relative_path(bad), "{bad}");
        }
    }
}
