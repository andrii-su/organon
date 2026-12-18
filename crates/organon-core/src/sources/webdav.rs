//! WebDAV (Nextcloud, ownCloud, Apache mod_dav, …) as a change source.
//!
//! Each sync walks the tree with `PROPFIND Depth: 1` per collection (many
//! servers refuse `Depth: infinity`) and returns a snapshot. The engine
//! downloads only objects whose `getetag` changed. On Nextcloud the key is
//! `oc:fileid`, which survives renames; elsewhere it is the path.

use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context};

use super::http::{HttpRequest, HttpTransport};
use super::{Change, ChangePage, ChangeSource, RemoteObject, SourceError};

const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
  <d:prop><d:resourcetype/><d:getetag/><d:getcontentlength/><oc:fileid/></d:prop>
</d:propfind>"#;

/// Walk deeper than this many collections and the sync fails instead of
/// running away on a server that lists itself in a loop.
const MAX_COLLECTIONS: usize = 100_000;

/// Mirrors one WebDAV collection.
pub struct WebDavSource<T: HttpTransport> {
    name: String,
    /// `scheme://host[:port]` of `base_url`.
    origin: String,
    /// Percent-encoded path of the collection, ending in `/`.
    base_path: String,
    /// `base_path` as [`normal_path`] compares it: servers and proxies
    /// encode paths differently (`%c3%a9` vs `%C3%A9` vs `é`, NFC vs NFD).
    base_normal: String,
    /// Number of `/` in `base_path`: a decoded href keeps the server's
    /// spelling of the name after that many segments.
    base_segments: usize,
    transport: T,
}

impl<T: HttpTransport> WebDavSource<T> {
    /// `base_url` is the collection to mirror, e.g.
    /// `https://cloud.example.com/remote.php/dav/files/me/notes/`.
    pub fn new(name: &str, base_url: &str, transport: T) -> anyhow::Result<Self> {
        let (scheme, rest) = base_url
            .split_once("://")
            .ok_or_else(|| anyhow!("WebDAV url needs a scheme: {base_url}"))?;
        if scheme != "https" && scheme != "http" {
            anyhow::bail!("WebDAV url must be http(s): {base_url}");
        }
        let (host, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let mut base_path = path.to_string();
        if !base_path.ends_with('/') {
            base_path.push('/');
        }
        let base_normal = normal_path(&base_path)
            .with_context(|| format!("WebDAV url has an invalid %-escape: {base_url}"))?;
        let base_segments = base_path.matches('/').count();
        Ok(Self {
            name: name.to_string(),
            origin: format!("{scheme}://{host}"),
            base_path,
            base_normal,
            base_segments,
            transport,
        })
    }

    fn propfind(&self, href: &str) -> Result<Vec<DavEntry>, SourceError> {
        let resp = self.transport.send(&HttpRequest {
            method: "PROPFIND".into(),
            url: format!("{}{}", self.origin, href),
            headers: vec![
                ("Depth".into(), "1".into()),
                (
                    "Content-Type".into(),
                    "application/xml; charset=utf-8".into(),
                ),
            ],
            body: Some(PROPFIND_BODY.into()),
        })?;
        resp.check_common()?;
        if resp.status != 207 {
            return Err(SourceError::Other(anyhow!(
                "PROPFIND {href}: HTTP {}",
                resp.status
            )));
        }
        Ok(parse_multistatus(&String::from_utf8_lossy(&resp.body)))
    }

    /// `href` (an absolute path or full URL) relative to the base collection,
    /// decoded; `None` outside it or for the collection itself.
    fn relative(&self, href: &str) -> Option<String> {
        let path = match href.split_once("://") {
            Some((_, rest)) => &rest[rest.find('/')?..],
            None => href,
        };
        let normal = normal_path(path)?;
        if !normal.starts_with(&self.base_normal) {
            return None; // outside the base, or the collection without its `/`
        }
        // Strip the base by segments, so names keep the server's spelling.
        let decoded = percent_decode(path)?;
        let rel = decoded
            .splitn(self.base_segments + 1, '/')
            .nth(self.base_segments)?;
        let rel = rel.trim_end_matches('/');
        (!rel.is_empty()).then(|| rel.to_string())
    }

    /// True when `href_path` names the base collection itself.
    fn is_base(&self, href_path: &str) -> bool {
        normal_path(href_path)
            .is_some_and(|p| p.trim_end_matches('/') == self.base_normal.trim_end_matches('/'))
    }
}

impl<T: HttpTransport> ChangeSource for WebDavSource<T> {
    fn name(&self) -> &str {
        &self.name
    }

    /// A full walk returns a snapshot. On Nextcloud/ownCloud (the root has an
    /// `oc:fileid`) a collection ETag changes whenever anything below it
    /// changes, so the cursor keeps the root ETag and an unchanged root ends
    /// the sync after one request. Other servers are walked every time.
    fn changes(&mut self, cursor: Option<&str>) -> Result<ChangePage, SourceError> {
        let mut changes = Vec::new();
        let mut queue = VecDeque::from([self.base_path.clone()]);
        let mut walked = 0usize;
        let mut root_etag = None;
        while let Some(collection) = queue.pop_front() {
            walked += 1;
            if walked > MAX_COLLECTIONS {
                return Err(SourceError::Other(anyhow!(
                    "more than {MAX_COLLECTIONS} collections"
                )));
            }
            let entries = self.propfind(&collection)?;
            if walked == 1 {
                root_etag = entries
                    .iter()
                    .find(|e| {
                        e.file_id.is_some() && href_path(&e.href).is_some_and(|p| self.is_base(&p))
                    })
                    .and_then(|e| e.etag.clone())
                    .map(|etag| format!("etag:{etag}"));
                if root_etag.is_some() && root_etag.as_deref() == cursor {
                    return Ok(ChangePage {
                        changes,
                        cursor: root_etag.unwrap_or_default(),
                        has_more: false,
                        snapshot: false,
                    });
                }
            }
            for entry in entries {
                let Some(href_path) = href_path(&entry.href) else {
                    continue;
                };
                let Some(rel) = self.relative(&href_path) else {
                    continue; // the collection itself, or outside the base
                };
                if entry.is_collection {
                    let mut next = href_path;
                    if !next.ends_with('/') {
                        next.push('/');
                    }
                    // A server may spell a collection's own href differently
                    // from its parent's listing: compare them normalized.
                    if normal_path(&next) != normal_path(&collection) {
                        queue.push_back(next);
                    }
                    continue;
                }
                let Some(etag) = entry.etag else { continue };
                changes.push(Change::Upsert(RemoteObject {
                    key: entry.file_id.unwrap_or_else(|| rel.clone()),
                    path: rel,
                    version: etag,
                    size: entry.size,
                    modified_at: None,
                    revision: None,
                    author: None,
                }));
            }
        }
        let cursor = root_etag.unwrap_or_else(|| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("listing:{now}")
        });
        Ok(ChangePage {
            changes,
            cursor,
            has_more: false,
            snapshot: true,
        })
    }

    fn fetch(&mut self, object: &RemoteObject) -> Result<Vec<u8>, SourceError> {
        let url = format!(
            "{}{}{}",
            self.origin,
            self.base_path,
            percent_encode_path(&object.path)
        );
        let resp = self.transport.send(&HttpRequest {
            method: "GET".into(),
            url,
            ..Default::default()
        })?;
        resp.check_common()?;
        match resp.status {
            200 => Ok(resp.body),
            status => Err(SourceError::Other(anyhow!(
                "GET {}: HTTP {status}",
                object.path
            ))),
        }
    }
}

/// The path part of an `href`, which may be an absolute path or a full URL.
fn href_path(href: &str) -> Option<String> {
    match href.split_once("://") {
        Some((_, rest)) => rest.find('/').map(|i| rest[i..].to_string()),
        None => Some(href.to_string()),
    }
}

/// The properties of one `<response>` in a multistatus body.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct DavEntry {
    href: String,
    is_collection: bool,
    etag: Option<String>,
    size: Option<u64>,
    file_id: Option<String>,
}

/// Parse the subset of a `207 Multi-Status` body that a PROPFIND needs.
///
/// Elements are matched by local name, so any namespace prefix works. There
/// is no DTD or entity expansion: only the five predefined entities and
/// numeric references are decoded. Properties inside a propstat whose status
/// is not 200 (e.g. `oc:fileid` 404 on plain WebDAV servers) are ignored.
fn parse_multistatus(xml: &str) -> Vec<DavEntry> {
    let mut entries = Vec::new();
    let mut current: Option<DavEntry> = None;
    let mut pending = DavEntry::default(); // props of the current propstat
    let mut stack: Vec<String> = Vec::new();
    let mut text = String::new();
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        text.push_str(&rest[..lt]);
        rest = &rest[lt..];
        let Some(gt) = rest.find('>') else { break };
        let tag = &rest[1..gt];
        rest = &rest[gt + 1..];
        if tag.starts_with('?') || tag.starts_with('!') {
            continue;
        }
        let closing = tag.starts_with('/');
        let self_closing = tag.ends_with('/');
        let name = tag
            .trim_start_matches('/')
            .trim_end_matches('/')
            .split_whitespace()
            .next()
            .unwrap_or("");
        let local = name.rsplit(':').next().unwrap_or(name).to_string();
        if closing {
            let value = decode_entities(text.trim());
            text.clear();
            match local.as_str() {
                "href" if stack.iter().rev().nth(1).map(String::as_str) == Some("response") => {
                    if let Some(c) = current.as_mut() {
                        c.href = value;
                    }
                }
                "getetag" => pending.etag = Some(value),
                "getcontentlength" => pending.size = value.parse().ok(),
                "fileid" => pending.file_id = Some(value).filter(|v| !v.is_empty()),
                "status" if stack.iter().rev().nth(1).map(String::as_str) == Some("propstat") => {
                    // "HTTP/1.1 200 OK": keep this propstat's props only if 200.
                    if value.split_whitespace().nth(1) != Some("200") {
                        pending = DavEntry::default();
                    }
                }
                "propstat" => {
                    if let Some(c) = current.as_mut() {
                        c.is_collection |= pending.is_collection;
                        c.etag = c.etag.take().or(pending.etag.take());
                        c.size = c.size.or(pending.size);
                        c.file_id = c.file_id.take().or(pending.file_id.take());
                    }
                    pending = DavEntry::default();
                }
                "response" => entries.extend(current.take()),
                _ => {}
            }
            stack.pop();
            continue;
        }
        text.clear();
        if local == "collection" && stack.last().map(String::as_str) == Some("resourcetype") {
            pending.is_collection = true;
        }
        if local == "response" {
            current = Some(DavEntry::default());
        }
        if !self_closing {
            stack.push(local);
        }
    }
    entries
}

pub(super) fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let Some(semi) = rest.find(';') else { break };
        let entity = &rest[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// An href path decoded and in Unicode NFC, for comparing paths that
/// servers, proxies and the config spell differently. `None` for an invalid
/// %-escape.
fn normal_path(path: &str) -> Option<String> {
    use unicode_normalization::UnicodeNormalization;
    Some(percent_decode(path)?.nfc().collect())
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub(super) fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests;
