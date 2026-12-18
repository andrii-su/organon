//! Which source revision and author produced a mirrored file's versions.
//!
//! The sync engine logs every version it writes to a mirror (content hash,
//! source revision, author) in the source's `state.db`. History events
//! carry the content hash of the file they saw, so an event in a mirror can
//! be matched to the source revision behind it, and `prepare_edit` can say
//! who last changed a synced file.

use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use super::config::SourceConfig;
use super::state::State;

/// One version of a mirrored file, as the sync engine wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceRevision {
    /// SHA-256 of the bytes written, as in history events.
    pub content_hash: String,
    /// The source's version of the object (blob id, ETag).
    pub version: String,
    /// Source revision behind it (git commit id), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Who made that revision, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// When the source says the object changed, Unix seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified_at: Option<i64>,
    /// When the engine wrote it, Unix seconds.
    pub synced_at: i64,
}

/// A file inside a source's mirror, with the versions synced into it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MirroredFile {
    /// The `[[sources]]` name.
    pub source: String,
    /// git | webdav | s3.
    pub kind: &'static str,
    /// The object's key in the source.
    pub key: String,
    /// Versions written, newest first (at most 50).
    pub revisions: Vec<SourceRevision>,
}

/// The source mirroring `path`, if it lies in a configured mirror that has
/// been synced. A file the engine never wrote (a local file in the mirror
/// directory) has no key and returns `None`.
pub fn mirrored_file(sources: &[SourceConfig], path: &Path) -> Result<Option<MirroredFile>> {
    for cfg in sources {
        let found = mirrored_file_at(
            &cfg.name,
            cfg.kind_name(),
            &cfg.mirror_dir(),
            &cfg.state_db(),
            path,
        )?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

/// [`mirrored_file`] for one source with its mirror and state database.
pub fn mirrored_file_at(
    source: &str,
    kind: &'static str,
    mirror: &Path,
    state_db: &Path,
    path: &Path,
) -> Result<Option<MirroredFile>> {
    let canonical = std::fs::canonicalize(mirror).ok();
    let Some(rel) = [Some(mirror.to_path_buf()), canonical]
        .into_iter()
        .flatten()
        .find_map(|m| path.strip_prefix(&m).ok().map(Path::to_path_buf))
    else {
        return Ok(None);
    };
    if !state_db.exists() {
        return Ok(None);
    }
    let rel = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    let state = State::open(state_db)?;
    let Some(tracked) = state.by_path(&rel)? else {
        return Ok(None);
    };
    Ok(Some(MirroredFile {
        source: source.to_string(),
        kind,
        revisions: state.revisions(&tracked.key)?,
        key: tracked.key,
    }))
}
