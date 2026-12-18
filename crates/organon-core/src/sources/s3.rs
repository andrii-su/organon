//! S3-compatible object storage (AWS S3, MinIO, Cloudflare R2, Backblaze B2,
//! Wasabi, …) as a change source.
//!
//! Each sync lists the prefix with `ListObjectsV2` (up to 1000 keys per page,
//! one [`ChangePage`] per page) and returns a snapshot; the engine downloads
//! only objects whose ETag changed. S3 has no rename, so the key is the
//! identity and a move is a delete plus a create. Requests are signed with
//! SigV4 by curl (`--aws-sigv4`); the keys reach curl on stdin.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::anyhow;

use super::http::{HttpRequest, HttpTransport};
use super::webdav::{decode_entities, percent_encode_path};
use super::{Change, ChangePage, ChangeSource, RemoteObject, SourceError};

/// S3 error codes on an object GET that mean the credentials, not the
/// object, are refused (an empty code: no S3 error body).
const CREDENTIAL_ERRORS: &[&str] = &[
    "",
    "InvalidAccessKeyId",
    "SignatureDoesNotMatch",
    "ExpiredToken",
    "InvalidToken",
    "AccountProblem",
    "AllAccessDisabled",
];

/// SHA-256 of an empty body: the payload hash of every request we send.
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Mirrors the objects under one bucket prefix.
pub struct S3Source<T: HttpTransport> {
    name: String,
    /// Bucket URL without a trailing `/`: `https://bucket.s3.region.amazonaws.com`
    /// (virtual-hosted) or `https://minio.example.com/bucket` (path-style).
    bucket_url: String,
    /// Key prefix to mirror: empty, or ending in `/`.
    prefix: String,
    transport: T,
}

/// One object in a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct S3Object {
    key: String,
    etag: String,
    size: Option<u64>,
    last_modified: Option<i64>,
}

/// One `ListObjectsV2` page.
#[derive(Debug, Default, PartialEq, Eq)]
struct ListPage {
    objects: Vec<S3Object>,
    next_token: Option<String>,
}

impl<T: HttpTransport> S3Source<T> {
    /// `prefix` limits the mirror to keys under it (`docs` and `docs/` are
    /// the same); the mirror holds the keys relative to it.
    pub fn new(
        name: &str,
        bucket_url: &str,
        prefix: Option<&str>,
        transport: T,
    ) -> anyhow::Result<Self> {
        let scheme = bucket_url.split_once("://").map(|(s, _)| s);
        if !matches!(scheme, Some("https" | "http")) {
            anyhow::bail!("S3 url must be http(s): {bucket_url}");
        }
        if bucket_url.contains('?') {
            anyhow::bail!("S3 url must not have a query: {bucket_url}");
        }
        let mut prefix = prefix.unwrap_or("").trim_matches('/').to_string();
        if !prefix.is_empty() {
            prefix.push('/');
        }
        Ok(Self {
            name: name.to_string(),
            bucket_url: bucket_url.trim_end_matches('/').to_string(),
            prefix,
            transport,
        })
    }

    /// GET with the S3 error code in failures. Listing errors are about the
    /// bucket. For one `object`, a 403 is an auth error only when the code
    /// says the credentials are wrong; others (an archived object, a key
    /// denied by policy) concern that object, which the engine skips.
    fn get(&self, url: String, object: bool) -> Result<Vec<u8>, SourceError> {
        let resp = self.transport.send(&HttpRequest {
            method: "GET".into(),
            url: url.clone(),
            headers: vec![("x-amz-content-sha256".into(), EMPTY_SHA256.into())],
            body: None,
        })?;
        if resp.status == 200 {
            return Ok(resp.body);
        }
        let code = s3_error_code(&resp.body).unwrap_or_default();
        if object && resp.status == 403 && !CREDENTIAL_ERRORS.contains(&code.as_str()) {
            return Err(SourceError::Other(anyhow!("GET {url}: HTTP 403 {code}")));
        }
        resp.check_common().map_err(|e| match e {
            SourceError::Auth(msg) => SourceError::Auth(format!("{msg} {code}")),
            other => other,
        })?;
        Err(SourceError::Other(anyhow!(
            "GET {url}: HTTP {} {code}",
            resp.status
        )))
    }

    fn list(&self, token: Option<&str>) -> Result<ListPage, SourceError> {
        // Parameters in canonical (sorted, fully encoded) form, so the SigV4
        // canonical request does not depend on how curl normalizes queries.
        let mut query = Vec::new();
        if let Some(token) = token {
            query.push(format!("continuation-token={}", encode_component(token)));
        }
        query.push("list-type=2".to_string());
        if !self.prefix.is_empty() {
            query.push(format!("prefix={}", encode_component(&self.prefix)));
        }
        let body = self.get(format!("{}/?{}", self.bucket_url, query.join("&")), false)?;
        parse_list(&String::from_utf8_lossy(&body)).ok_or_else(|| {
            SourceError::Other(anyhow!("listing {}: not a ListBucketResult", self.name))
        })
    }
}

impl<T: HttpTransport> ChangeSource for S3Source<T> {
    fn name(&self) -> &str {
        &self.name
    }

    /// `cursor` is `page:<token>` inside a listing; anything else (or none)
    /// starts a new listing.
    fn changes(&mut self, cursor: Option<&str>) -> Result<ChangePage, SourceError> {
        let token = cursor.and_then(|c| c.strip_prefix("page:"));
        let page = self.list(token)?;
        let changes = page
            .objects
            .into_iter()
            .filter_map(|o| {
                let rel = o.key.strip_prefix(&self.prefix)?;
                // "dir/" placeholder objects carry no content.
                (!rel.is_empty() && !rel.ends_with('/')).then(|| {
                    Change::Upsert(RemoteObject {
                        path: rel.to_string(),
                        key: o.key.clone(),
                        version: o.etag,
                        size: o.size,
                        modified_at: o.last_modified,
                        revision: None,
                        author: None,
                    })
                })
            })
            .collect();
        let (cursor, has_more) = match page.next_token {
            Some(next) => (format!("page:{next}"), true),
            None => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                (format!("listed:{now}"), false)
            }
        };
        Ok(ChangePage {
            changes,
            cursor,
            has_more,
            snapshot: true,
        })
    }

    fn fetch(&mut self, object: &RemoteObject) -> Result<Vec<u8>, SourceError> {
        let url = format!("{}/{}", self.bucket_url, percent_encode_path(&object.key));
        self.get(url, true)
    }
}

/// Text of the first `<name>…</name>` element in `xml`, entities decoded.
fn element(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{name}>"))? + start;
    Some(decode_entities(&xml[start..end]))
}

/// Parse a `ListBucketResult`; `None` when the body is not one.
///
/// S3 elements carry no namespace prefix and keys are entity-encoded, so the
/// `<Contents>` blocks can be split on their tags.
fn parse_list(xml: &str) -> Option<ListPage> {
    if !xml.contains("<ListBucketResult") {
        return None;
    }
    // An entry without a key or ETag fails the page: dropping it would make
    // the snapshot delete the mirrored copy.
    let objects = xml
        .split("<Contents>")
        .skip(1)
        .map(|block| {
            let block = &block[..block.find("</Contents>")?];
            Some(S3Object {
                key: element(block, "Key")?,
                etag: element(block, "ETag")?.trim_matches('"').to_string(),
                size: element(block, "Size").and_then(|s| s.parse().ok()),
                last_modified: element(block, "LastModified").and_then(|t| parse_iso8601(&t)),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let truncated = element(xml, "IsTruncated").as_deref() == Some("true");
    let next_token = element(xml, "NextContinuationToken").filter(|_| truncated);
    if truncated && next_token.is_none() {
        return None; // a truncated page without a token cannot be continued
    }
    Some(ListPage {
        objects,
        next_token,
    })
}

/// The `<Code>` of an S3 error body (`NoSuchBucket`, `SignatureDoesNotMatch`).
fn s3_error_code(body: &[u8]) -> Option<String> {
    element(&String::from_utf8_lossy(body), "Code")
}

/// `2024-03-01T12:30:05.000Z` → Unix seconds (UTC only, as S3 sends).
pub(crate) fn parse_iso8601(s: &str) -> Option<i64> {
    let (date, time) = s.strip_suffix('Z')?.split_once('T')?;
    let mut d = date.splitn(3, '-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let mut t = time.splitn(3, ':');
    let (hh, mm) = (
        t.next()?.parse::<i64>().ok()?,
        t.next()?.parse::<i64>().ok()?,
    );
    let ss = t.next()?.split('.').next()?.parse::<i64>().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

/// Percent-encode a query value: everything but unreserved characters.
fn encode_component(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
