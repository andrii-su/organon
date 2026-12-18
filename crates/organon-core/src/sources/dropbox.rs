//! Dropbox as a change source.
//!
//! The first sync lists the folder recursively (`files/list_folder`); later
//! syncs pass the saved cursor to `files/list_folder/continue`, which
//! returns only what changed. Keys are Dropbox's lowercased paths, so a
//! deleted entry (which does not say whether it was a file or a folder)
//! removes the key and everything below it. A rename arrives as a delete
//! and a new file. Files are downloaded by revision (`rev:`), so the bytes
//! match the listed version; a revision gone since the listing falls back
//! to the current file at its path.
//!
//! Auth: an access token from the environment or a token file kept fresh
//! by something else (see [`super::token`]). API reference:
//! <https://docs.dropboxapi.com/dropbox-api/docs/detecting-changes>.

use anyhow::anyhow;
use log::{debug, warn};
use serde::Deserialize;

use super::http::{HttpRequest, HttpResponse, HttpTransport};
use super::s3::parse_iso8601;
use super::token::BearerToken;
use super::{Change, ChangePage, ChangeSource, RemoteObject, SourceError};

const API_URL: &str = "https://api.dropboxapi.com/2";
const CONTENT_URL: &str = "https://content.dropboxapi.com/2";

/// Mirrors one Dropbox folder.
pub struct DropboxSource<T: HttpTransport> {
    name: String,
    /// Folder to mirror, lowercased, `""` for the whole Dropbox, else
    /// `/a/b` (no trailing slash).
    root: String,
    token: BearerToken,
    transport: T,
    api_url: String,
    content_url: String,
}

impl<T: HttpTransport> DropboxSource<T> {
    /// `folder` is a Dropbox path such as `/Notes` (`""` or `/` for all).
    pub fn new(name: &str, folder: &str, token: BearerToken, transport: T) -> Self {
        // Dropbox paths are case-insensitive; keys are its `path_lower`.
        let root = lower(folder.trim().trim_end_matches('/'));
        let root = if root.is_empty() {
            String::new()
        } else if root.starts_with('/') {
            root
        } else {
            format!("/{root}")
        };
        Self {
            name: name.to_string(),
            root,
            token,
            transport,
            api_url: API_URL.to_string(),
            content_url: CONTENT_URL.to_string(),
        }
    }

    /// Point the API at other base URLs (tests).
    #[cfg(test)]
    fn with_urls(mut self, api: &str, content: &str) -> Self {
        self.api_url = api.to_string();
        self.content_url = content.to_string();
        self
    }

    /// Send with the current token; a token file rejected as expired is
    /// re-read once, in case it was refreshed meanwhile.
    fn send(&self, mut req: HttpRequest) -> Result<HttpResponse, SourceError> {
        let mut retried = false;
        loop {
            let token = self.token.get()?;
            req.headers
                .retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
            req.headers
                .push(("Authorization".into(), format!("Bearer {token}")));
            let resp = self.transport.send(&req)?;
            if resp.status == 401 && self.token.reloadable() && !retried {
                retried = true;
                continue;
            }
            return Ok(resp);
        }
    }

    fn rpc(&self, endpoint: &str, body: serde_json::Value) -> Result<ListResult, SourceError> {
        let resp = self.send(HttpRequest {
            method: "POST".into(),
            url: format!("{}/{endpoint}", self.api_url),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: Some(body.to_string()),
        })?;
        if resp.status == 409 {
            let summary = error_summary(&resp);
            // `reset`: the cursor expired. A `path` error on `continue`: the
            // cursor's folder was deleted (or moved); listing again either
            // finds it or reports the missing folder.
            let relist = summary.starts_with("reset")
                || (endpoint.ends_with("/continue") && summary.starts_with("path"));
            if relist {
                return Err(SourceError::CursorExpired);
            }
            return Err(SourceError::Other(anyhow!("Dropbox {endpoint}: {summary}")));
        }
        check(&resp, endpoint)?;
        serde_json::from_slice(&resp.body)
            .map_err(|e| SourceError::Other(anyhow!("Dropbox {endpoint}: bad JSON: {e}")))
    }

    /// Path of `entry` under the mirror root, or `None` outside it.
    fn relative(&self, lower: &str, display: &str) -> Option<String> {
        let inside = if self.root.is_empty() {
            lower.starts_with('/')
        } else {
            lower
                .strip_prefix(&self.root)
                .is_some_and(|rest| rest.starts_with('/'))
        };
        if !inside {
            return None;
        }
        // Drop as many components of the display path as the root has; the
        // lowercased and display paths have the same components.
        let depth = self.root.split('/').filter(|c| !c.is_empty()).count();
        let rel: Vec<&str> = display
            .split('/')
            .filter(|c| !c.is_empty())
            .skip(depth)
            .collect();
        (!rel.is_empty()).then(|| rel.join("/"))
    }

    fn to_change(&self, entry: Entry) -> Option<Change> {
        let lower = entry.path_lower?;
        match entry.tag.as_str() {
            "file" => {
                let display = entry.path_display.unwrap_or_else(|| lower.clone());
                let path = self.relative(&lower, &display)?;
                if entry.rev.is_none() {
                    warn!("Dropbox entry {display} has no rev; left out");
                }
                let rev = entry.rev?;
                Some(Change::Upsert(RemoteObject {
                    key: lower,
                    path,
                    version: rev.clone(),
                    size: entry.size,
                    modified_at: entry.server_modified.as_deref().and_then(parse_iso8601),
                    // Dropbox's revision of the file; the API names no author.
                    revision: Some(rev),
                    author: None,
                }))
            }
            "deleted" => {
                self.relative(&lower, &lower)?;
                Some(Change::DeleteTree { key: lower })
            }
            // Folders exist through their files.
            _ => None,
        }
    }
}

impl<T: HttpTransport> ChangeSource for DropboxSource<T> {
    fn name(&self) -> &str {
        &self.name
    }

    fn changes(&mut self, cursor: Option<&str>) -> Result<ChangePage, SourceError> {
        let (result, snapshot) = match cursor {
            None => (
                self.rpc(
                    "files/list_folder",
                    serde_json::json!({
                        "path": self.root,
                        "recursive": true,
                        "include_deleted": false,
                    }),
                )?,
                true,
            ),
            Some(cursor) => (
                self.rpc(
                    "files/list_folder/continue",
                    serde_json::json!({ "cursor": cursor }),
                )?,
                false,
            ),
        };
        let mut changes: Vec<Change> = result
            .entries
            .into_iter()
            .filter_map(|e| self.to_change(e))
            .collect();
        // Deletes first (stable), so a path freed in this page (a folder
        // deleted and a file created in its place) is free before writes.
        changes.sort_by_key(|c| !matches!(c, Change::DeleteTree { .. }));
        Ok(ChangePage {
            changes,
            cursor: result.cursor,
            has_more: result.has_more,
            snapshot,
        })
    }

    fn fetch(&mut self, object: &RemoteObject) -> Result<Vec<u8>, SourceError> {
        // By the listed revision, so the bytes match `version`. That
        // revision can be gone (the file changed or was deleted since it
        // was listed): then the current file at its path, which a later
        // page lists with its new revision; or `Gone` if it was deleted.
        let rev = format!("rev:{}", object.version);
        match self.download(&rev)? {
            Some(bytes) => Ok(bytes),
            None => self.download(&object.key)?.ok_or(SourceError::Gone),
        }
    }
}

impl<T: HttpTransport> DropboxSource<T> {
    /// Bytes at `path` (a `rev:` or a path); `None` on a 409 (not found).
    fn download(&self, path: &str) -> Result<Option<Vec<u8>>, SourceError> {
        let arg = header_safe_json(&serde_json::json!({ "path": path }));
        let resp = self.send(HttpRequest {
            method: "POST".into(),
            url: format!("{}/files/download", self.content_url),
            headers: vec![("Dropbox-API-Arg".into(), arg)],
            body: None,
        })?;
        if resp.status == 409 {
            debug!("Dropbox download {path}: {}", error_summary(&resp));
            return Ok(None);
        }
        check(&resp, "files/download")?;
        Ok(Some(resp.body))
    }
}

/// Lowercase like Dropbox's `path_lower`: character by character, without
/// Rust's context rules (a final sigma stays `σ`).
fn lower(s: &str) -> String {
    s.chars().flat_map(char::to_lowercase).collect()
}

/// JSON for the `Dropbox-API-Arg` header: non-ASCII characters and 0x7F as
/// `\uXXXX` escapes (UTF-16, so surrogate pairs above U+FFFF).
fn header_safe_json(value: &serde_json::Value) -> String {
    let mut out = String::new();
    for c in value.to_string().chars() {
        if c.is_ascii() && c != '\x7f' {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// Map auth and throttling statuses; any other non-200 is an error.
fn check(resp: &HttpResponse, what: &str) -> Result<(), SourceError> {
    if resp.status == 401 {
        return Err(SourceError::Auth(format!(
            "Dropbox {what}: {}",
            error_summary(resp)
        )));
    }
    resp.check_common()?;
    if resp.status != 200 {
        return Err(SourceError::Other(anyhow!(
            "Dropbox {what}: HTTP {} {}",
            resp.status,
            error_summary(resp)
        )));
    }
    Ok(())
}

/// `error_summary` of a Dropbox error body (`reset/..`, `path/not_found/..`).
fn error_summary(resp: &HttpResponse) -> String {
    serde_json::from_slice::<serde_json::Value>(&resp.body)
        .ok()
        .and_then(|v| v.get("error_summary")?.as_str().map(str::to_string))
        .unwrap_or_else(|| {
            String::from_utf8_lossy(&resp.body)
                .chars()
                .take(200)
                .collect()
        })
}

#[derive(Deserialize)]
struct ListResult {
    entries: Vec<Entry>,
    cursor: String,
    has_more: bool,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = ".tag")]
    tag: String,
    path_lower: Option<String>,
    path_display: Option<String>,
    rev: Option<String>,
    size: Option<u64>,
    server_modified: Option<String>,
}

#[cfg(test)]
mod tests;
