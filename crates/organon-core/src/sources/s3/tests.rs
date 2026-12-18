use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::super::http::CurlTransport;
use super::super::{SyncEngine, SyncOptions};
use super::*;

const LIST_SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>bucket</Name><Prefix>docs/</Prefix><KeyCount>2</KeyCount>
  <IsTruncated>true</IsTruncated>
  <NextContinuationToken>1ueGcxLPRx1Tr/XYExHnhbYLgveDs2J/wm36Hy4vbOwM=</NextContinuationToken>
  <Contents>
    <Key>docs/R&amp;D plan.md</Key>
    <LastModified>2024-03-01T12:30:05.000Z</LastModified>
    <ETag>&quot;9b2cf535f27731c974343645a3985328&quot;</ETag>
    <Size>12</Size><StorageClass>STANDARD</StorageClass>
  </Contents>
  <Contents>
    <Key>docs/big.bin</Key>
    <LastModified>2024-03-02T00:00:00Z</LastModified>
    <ETag>"d41d8cd98f00b204e9800998ecf8427e-3"</ETag>
    <Size>15728640</Size>
  </Contents>
</ListBucketResult>"#;

#[test]
fn parses_list_pages_with_entities_and_multipart_etags() {
    let page = parse_list(LIST_SAMPLE).unwrap();
    assert_eq!(
        page.next_token.as_deref(),
        Some("1ueGcxLPRx1Tr/XYExHnhbYLgveDs2J/wm36Hy4vbOwM=")
    );
    assert_eq!(
        page.objects[0],
        S3Object {
            key: "docs/R&D plan.md".into(),
            etag: "9b2cf535f27731c974343645a3985328".into(),
            size: Some(12),
            last_modified: Some(1_709_296_205),
        }
    );
    assert_eq!(page.objects[1].etag, "d41d8cd98f00b204e9800998ecf8427e-3");
    assert!(parse_list("<Error><Code>NoSuchBucket</Code></Error>").is_none());
    let truncated_without_token = LIST_SAMPLE.replace("NextContinuationToken", "Other");
    assert!(parse_list(&truncated_without_token).is_none());
    let entry_without_etag = LIST_SAMPLE
        .replacen("<ETag>", "<Other>", 1)
        .replacen("</ETag>", "</Other>", 1);
    assert!(
        parse_list(&entry_without_etag).is_none(),
        "a dropped entry would be deleted"
    );
}

#[test]
fn iso8601_and_query_encoding() {
    assert_eq!(parse_iso8601("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(parse_iso8601("2000-02-29T23:59:59.999Z"), Some(951_868_799));
    assert_eq!(parse_iso8601("2024-13-01T00:00:00Z"), None);
    assert_eq!(parse_iso8601("2024-03-01 00:00:00"), None);
    assert_eq!(encode_component("a/b c+=~"), "a%2Fb%20c%2B%3D~");
}

#[test]
fn rejects_non_http_urls_and_normalizes_prefixes() {
    let t = || CurlTransport::new(None);
    assert!(S3Source::new("x", "s3://bucket", None, t()).is_err());
    assert!(S3Source::new("x", "https://h/b?x=1", None, t()).is_err());
    let s = S3Source::new("x", "https://h/bucket/", Some("/docs"), t()).unwrap();
    assert_eq!(
        (s.bucket_url.as_str(), s.prefix.as_str()),
        ("https://h/bucket", "docs/")
    );
}

// ── fake S3 (path-style) ───────────────────────────────────────────────────

const BUCKET: &str = "/bucket";
const KEY_ID: &str = "AKIDEXAMPLE";
const PAGE_SIZE: usize = 2;

#[derive(Default)]
struct FakeS3 {
    /// Key → (etag, body).
    objects: BTreeMap<String, (String, String)>,
    /// Answer the next N requests with 503 SlowDown.
    throttle: usize,
    gets: usize,
    lists: usize,
    /// Every request target, to check that keys never reach the URL query.
    targets: Vec<String>,
    /// Keys whose GET fails with 403 InvalidObjectState (Glacier).
    archived: Vec<String>,
}

impl FakeS3 {
    fn put(&mut self, key: &str, body: &str) {
        let etag = format!("{:x}", body.len() * 31 + self.objects.len());
        self.objects.insert(key.into(), (etag, body.into()));
    }

    fn list(&self, query: &BTreeMap<String, String>) -> String {
        let prefix = query.get("prefix").cloned().unwrap_or_default();
        let start: usize = query
            .get("continuation-token")
            .map(|t| t.trim_start_matches("tok-").parse().unwrap())
            .unwrap_or(0);
        let keys: Vec<_> = self
            .objects
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .collect();
        let page = keys.iter().skip(start).take(PAGE_SIZE);
        let mut out = String::from(
            r#"<?xml version="1.0"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">"#,
        );
        for (key, (etag, body)) in page {
            out.push_str(&format!(
                "<Contents><Key>{}</Key><LastModified>2024-03-01T12:30:05.000Z</LastModified><ETag>&quot;{etag}&quot;</ETag><Size>{}</Size></Contents>",
                key.replace('&', "&amp;"),
                body.len()
            ));
        }
        let more = start + PAGE_SIZE < keys.len();
        out.push_str(&format!("<IsTruncated>{more}</IsTruncated>"));
        if more {
            out.push_str(&format!(
                "<NextContinuationToken>tok-{}</NextContinuationToken>",
                start + PAGE_SIZE
            ));
        }
        out.push_str("</ListBucketResult>");
        out
    }
}

fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// A SigV4 header from curl for our key, scoped to us-east-1/s3, signing
/// the payload hash and date headers. (The signature itself is curl's job.)
fn signed_by_us(auth: Option<&str>, content_sha: Option<&str>) -> bool {
    let Some(auth) = auth else { return false };
    auth.starts_with(&format!("AWS4-HMAC-SHA256 Credential={KEY_ID}/"))
        && auth.contains("/us-east-1/s3/aws4_request")
        && auth.contains("x-amz-content-sha256")
        && auth.contains("x-amz-date")
        && auth.contains("Signature=")
        && content_sha == Some(EMPTY_SHA256)
}

fn serve(s3: Arc<Mutex<FakeS3>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut headers = BTreeMap::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            let len: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            let target = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_string();
            let (path, query) = target.split_once('?').unwrap_or((&target, ""));
            let query: BTreeMap<String, String> = query
                .split('&')
                .filter_map(|kv| kv.split_once('='))
                .map(|(k, v)| (k.to_string(), decode(v)))
                .collect();

            let mut s3 = s3.lock().unwrap();
            s3.targets.push(target.clone());
            let (status, extra, payload) = if s3.throttle > 0 {
                s3.throttle -= 1;
                (
                    503,
                    "Retry-After: 1\r\n",
                    "<Error><Code>SlowDown</Code></Error>".to_string(),
                )
            } else if !signed_by_us(
                headers.get("authorization").map(String::as_str),
                headers.get("x-amz-content-sha256").map(String::as_str),
            ) {
                (
                    403,
                    "",
                    "<Error><Code>SignatureDoesNotMatch</Code></Error>".to_string(),
                )
            } else if path == format!("{BUCKET}/")
                && query.get("list-type").map(String::as_str) == Some("2")
            {
                s3.lists += 1;
                (200, "", s3.list(&query))
            } else if let Some(key) = path.strip_prefix(&format!("{BUCKET}/")) {
                s3.gets += 1;
                let key = decode(key);
                if s3.archived.contains(&key) {
                    (
                        403,
                        "",
                        "<Error><Code>InvalidObjectState</Code></Error>".to_string(),
                    )
                } else {
                    match s3.objects.get(&key) {
                        Some((_, body)) => (200, "", body.clone()),
                        None => (404, "", "<Error><Code>NoSuchKey</Code></Error>".to_string()),
                    }
                }
            } else {
                (400, "", String::new())
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
        }
    });
    format!("http://{addr}{BUCKET}")
}

fn no_sleep() -> SyncOptions {
    SyncOptions {
        max_retries: 3,
        max_backoff: Duration::from_secs(1),
        sleep: Box::new(|_| {}),
        ..SyncOptions::default()
    }
}

fn transport(secret: &str) -> CurlTransport {
    CurlTransport::aws_s3(KEY_ID.into(), secret.into(), "us-east-1")
}

#[test]
fn mirrors_a_bucket_prefix_through_signed_curl_requests() {
    let s3 = Arc::new(Mutex::new(FakeS3::default()));
    {
        let mut s = s3.lock().unwrap();
        s.put("docs/R&D plan.md", "plan");
        s.put("docs/a/b c.txt", "nested");
        s.put("docs/empty-dir/", "");
        s.put("docs/keep.txt", "keep");
        s.put("docs/old.txt", "old");
        s.put("other/skip.txt", "outside the prefix");
    }
    let url = serve(s3.clone());
    let tmp = tempfile::tempdir().unwrap();
    let mirror = tmp.path().join("mirror");
    let mut engine = SyncEngine::open(&mirror, &tmp.path().join("state.db")).unwrap();
    let mut source = S3Source::new("bucket", &url, Some("docs"), transport("s3cret")).unwrap();

    let r = engine.sync(&mut source, &no_sleep()).unwrap();
    assert_eq!(r.created, 4, "{r:?}");
    assert_eq!(r.pages, 3, "5 keys under docs/ in pages of 2");
    assert_eq!(
        std::fs::read_to_string(mirror.join("R&D plan.md")).unwrap(),
        "plan"
    );
    assert_eq!(
        std::fs::read_to_string(mirror.join("a/b c.txt")).unwrap(),
        "nested"
    );
    assert!(
        !mirror.join("empty-dir").exists(),
        "directory markers are skipped"
    );
    assert!(!mirror.join("skip.txt").exists());

    // Edit, delete, move (a new key); the server throttles once.
    {
        let mut s = s3.lock().unwrap();
        s.put("docs/keep.txt", "keep, edited");
        s.objects.remove("docs/old.txt");
        let moved = s.objects.remove("docs/a/b c.txt").unwrap();
        s.objects.insert("docs/archive/b c.txt".into(), moved);
        s.throttle = 1;
        s.gets = 0;
    }
    let r = engine.sync(&mut source, &no_sleep()).unwrap();
    assert_eq!((r.created, r.updated, r.deleted), (1, 1, 2), "{r:?}");
    assert_eq!(
        s3.lock().unwrap().gets,
        2,
        "only the edited and the moved object"
    );
    assert_eq!(
        std::fs::read_to_string(mirror.join("keep.txt")).unwrap(),
        "keep, edited"
    );
    assert!(mirror.join("archive/b c.txt").exists());
    assert!(!mirror.join("old.txt").exists());
    assert!(!mirror.join("a").exists());

    let targets = &s3.lock().unwrap().targets;
    assert!(targets.iter().all(|t| !t.contains("s3cret")), "{targets:?}");
}

#[test]
fn wrong_secret_is_an_auth_error_and_names_no_secret() {
    let s3 = Arc::new(Mutex::new(FakeS3::default()));
    let url = serve(s3);
    // The fake server cannot check the signature, so a missing key id stands
    // in for a bad secret: both come back as 403.
    let bad = CurlTransport::aws_s3("OTHERKEY".into(), "wrong".into(), "us-east-1");
    let mut source = S3Source::new("bucket", &url, None, bad).unwrap();
    match source.changes(None) {
        Err(SourceError::Auth(msg)) => assert!(!msg.contains("wrong"), "{msg}"),
        other => panic!("expected an auth error, got {other:?}"),
    }
}

#[test]
fn an_archived_object_is_skipped_and_the_rest_synced() {
    let s3 = Arc::new(Mutex::new(FakeS3::default()));
    {
        let mut s = s3.lock().unwrap();
        s.put("cold.bin", "glacier");
        s.put("warm.txt", "here");
        s.archived.push("cold.bin".into());
    }
    let url = serve(s3.clone());
    let tmp = tempfile::tempdir().unwrap();
    let mut engine = SyncEngine::open(&tmp.path().join("m"), &tmp.path().join("state.db")).unwrap();
    let mut source = S3Source::new("bucket", &url, None, transport("s3cret")).unwrap();
    let r = engine.sync(&mut source, &no_sleep()).unwrap();
    assert_eq!(r.created, 1, "{r:?}");
    assert!(r.skipped[0].contains("InvalidObjectState"), "{r:?}");
}
