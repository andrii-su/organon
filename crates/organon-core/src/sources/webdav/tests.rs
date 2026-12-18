use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::super::http::CurlTransport;
use super::super::{SyncEngine, SyncOptions};
use super::*;

const NEXTCLOUD_SAMPLE: &str = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
 <d:response>
  <d:href>/remote.php/dav/files/me/notes/</d:href>
  <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype>
   <d:getetag>&quot;dir1&quot;</d:getetag><oc:fileid>10</oc:fileid></d:prop>
   <d:status>HTTP/1.1 200 OK</d:status></d:propstat>
 </d:response>
 <d:response>
  <d:href>/remote.php/dav/files/me/notes/Plan%20A.md</d:href>
  <d:propstat><d:prop><d:resourcetype/><d:getetag>&quot;e1&quot;</d:getetag>
   <d:getcontentlength>12</d:getcontentlength><oc:fileid>11</oc:fileid></d:prop>
   <d:status>HTTP/1.1 200 OK</d:status></d:propstat>
 </d:response>
 <D:response xmlns:D="DAV:">
  <D:href>http://example.com/remote.php/dav/files/me/notes/x.txt</D:href>
  <D:propstat><D:prop><D:getetag>"e2"</D:getetag><D:resourcetype/></D:prop>
   <D:status>HTTP/1.1 200 OK</D:status></D:propstat>
  <D:propstat><D:prop><oc:fileid/></D:prop>
   <D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>
 </D:response>
</d:multistatus>"#;

#[test]
fn parses_multistatus_with_any_prefix_and_failed_propstats() {
    let entries = parse_multistatus(NEXTCLOUD_SAMPLE);
    assert_eq!(entries.len(), 3);
    assert!(entries[0].is_collection);
    assert_eq!(
        entries[1],
        DavEntry {
            href: "/remote.php/dav/files/me/notes/Plan%20A.md".into(),
            is_collection: false,
            etag: Some("\"e1\"".into()),
            size: Some(12),
            file_id: Some("11".into()),
        }
    );
    assert_eq!(entries[2].etag.as_deref(), Some("\"e2\""));
    assert_eq!(entries[2].file_id, None, "a 404 propstat is ignored");
}

#[test]
fn entities_and_percent_encoding_round_trip() {
    assert_eq!(
        decode_entities("a &amp; b &lt;&#x41;&#66;&gt; &bogus;"),
        "a & b <AB> &bogus;"
    );
    assert_eq!(
        percent_decode("Plan%20A%C3%A9.md").as_deref(),
        Some("Plan Aé.md")
    );
    assert_eq!(
        percent_encode_path("dir/Plan Aé.md"),
        "dir/Plan%20A%C3%A9.md"
    );
    assert_eq!(percent_decode("%zz"), None);
}

// ── fake server ─────────────────────────────────────────────────────────────

const BASE: &str = "/remote.php/dav/files/me/notes/";
const AUTH: &str = "Basic bWU6czNjcmV0"; // me:s3cret

#[derive(Default)]
struct Dav {
    /// Decoded relative path → (file id, etag, body).
    files: BTreeMap<String, (String, String, String)>,
    /// Answer the next N requests with 429.
    throttle: usize,
    gets: usize,
    propfinds: usize,
    /// Act like plain WebDAV: collections have no `oc:fileid`.
    plain: bool,
}

impl Dav {
    fn put(&mut self, path: &str, id: &str, body: &str) {
        let etag = format!("\"{}-{}\"", id, body.len() + self.files.len());
        self.files
            .insert(path.into(), (id.into(), etag, body.into()));
    }

    fn propfind(&self, dir: &str) -> String {
        let rel_dir = percent_decode(dir.strip_prefix(BASE).unwrap_or("")).unwrap();
        let mut out = String::from(
            r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">"#,
        );
        // Like Nextcloud: a collection's ETag changes with anything below it.
        let collection = |href: &str| {
            let rel = percent_decode(href.strip_prefix(BASE).unwrap_or("")).unwrap();
            let tag: String = self
                .files
                .iter()
                .filter(|(p, _)| p.starts_with(&rel))
                .map(|(p, (_, etag, _))| format!("{p}={etag};"))
                .collect();
            let id = if self.plain {
                String::new()
            } else {
                format!("<oc:fileid>dir-{}</oc:fileid>", rel.len())
            };
            format!("<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:getetag>&quot;{:x}&quot;</d:getetag>{id}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>", tag.len() * 7919 + tag.bytes().map(usize::from).sum::<usize>())
        };
        out.push_str(&collection(dir));
        let mut subdirs = std::collections::BTreeSet::new();
        for (path, (id, etag, body)) in &self.files {
            let Some(rest) = path.strip_prefix(&rel_dir) else {
                continue;
            };
            match rest.split_once('/') {
                Some((sub, _)) => {
                    subdirs.insert(format!("{BASE}{}/", percent_encode_path(&format!("{rel_dir}{sub}"))));
                }
                None => out.push_str(&format!(
                    "<d:response><d:href>{BASE}{}</d:href><d:propstat><d:prop><d:resourcetype/><d:getetag>{}</d:getetag><d:getcontentlength>{}</d:getcontentlength><oc:fileid>{id}</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                    percent_encode_path(path),
                    etag.replace('"', "&quot;"),
                    body.len()
                )),
            }
        }
        for sub in subdirs {
            out.push_str(&collection(&sub));
        }
        out.push_str("</d:multistatus>");
        out
    }
}

/// Serve `dav` on a loopback port until the test ends; returns the base URL.
fn serve(dav: Arc<Mutex<Dav>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                }
            }
            let header = |name: &str| {
                headers
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.clone())
            };
            let len: usize = header("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            let mut parts = request_line.split_whitespace();
            let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));

            let mut dav = dav.lock().unwrap();
            let (status, extra, payload) = if dav.throttle > 0 {
                dav.throttle -= 1;
                (429, "Retry-After: 2\r\n", String::new())
            } else if header("authorization").as_deref() != Some(AUTH) {
                (401, "", String::new())
            } else if method == "PROPFIND" {
                dav.propfinds += 1;
                (207, "", dav.propfind(target))
            } else if method == "GET" {
                dav.gets += 1;
                let rel = percent_decode(target.strip_prefix(BASE).unwrap_or("")).unwrap();
                match dav.files.get(&rel) {
                    Some((_, _, body)) => (200, "", body.clone()),
                    None => (404, "", String::new()),
                }
            } else {
                (405, "", String::new())
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
        }
    });
    format!("http://{addr}{BASE}")
}

fn no_sleep() -> SyncOptions {
    SyncOptions {
        max_retries: 3,
        max_backoff: Duration::from_secs(1),
        sleep: Box::new(|_| {}),
        ..SyncOptions::default()
    }
}

#[test]
fn mirrors_a_webdav_tree_through_curl() {
    let dav = Arc::new(Mutex::new(Dav::default()));
    {
        let mut d = dav.lock().unwrap();
        d.put("Plan A.md", "11", "plan a");
        d.put("deep/dir/notes.txt", "12", "notes");
        d.put("keep.txt", "13", "keep");
    }
    let url = serve(dav.clone());
    let tmp = tempfile::tempdir().unwrap();
    let mirror = tmp.path().join("mirror");
    let mut engine = SyncEngine::open(&mirror, &tmp.path().join("state.db")).unwrap();
    let creds = Some(("me".to_string(), "s3cret".to_string()));
    let mut source = WebDavSource::new("cloud", &url, CurlTransport::new(creds)).unwrap();

    let r = engine.sync(&mut source, &no_sleep()).unwrap();
    assert_eq!(r.created, 3, "{r:?}");
    assert_eq!(
        std::fs::read_to_string(mirror.join("Plan A.md")).unwrap(),
        "plan a"
    );
    assert_eq!(
        std::fs::read_to_string(mirror.join("deep/dir/notes.txt")).unwrap(),
        "notes"
    );

    // Rename (same file id), edit, delete; the server throttles once.
    {
        let mut d = dav.lock().unwrap();
        let moved = d.files.remove("deep/dir/notes.txt").unwrap();
        d.files.insert("archive/notes.txt".into(), moved);
        d.put("keep.txt", "13", "keep, edited");
        d.files.remove("Plan A.md");
        d.throttle = 1;
        d.gets = 0;
    }
    let r = engine.sync(&mut source, &no_sleep()).unwrap();
    assert_eq!((r.renamed, r.updated, r.deleted), (1, 1, 1), "{r:?}");
    assert_eq!(
        dav.lock().unwrap().gets,
        1,
        "only the edited file is downloaded"
    );
    assert_eq!(
        std::fs::read_to_string(mirror.join("archive/notes.txt")).unwrap(),
        "notes"
    );
    assert!(!mirror.join("deep").exists());
    assert!(!mirror.join("Plan A.md").exists());
}

#[test]
fn wrong_credentials_are_an_auth_error() {
    let dav = Arc::new(Mutex::new(Dav::default()));
    let url = serve(dav);
    let creds = Some(("me".to_string(), "wrong".to_string()));
    let mut source = WebDavSource::new("cloud", &url, CurlTransport::new(creds)).unwrap();
    assert!(matches!(source.changes(None), Err(SourceError::Auth(_))));
}

#[test]
fn rejects_non_http_urls() {
    assert!(WebDavSource::new("x", "file:///etc", CurlTransport::new(None)).is_err());
    assert!(WebDavSource::new("x", "cloud.example.com/dav", CurlTransport::new(None)).is_err());
}

#[test]
fn unchanged_nextcloud_root_ends_the_sync_after_one_request() {
    for plain in [false, true] {
        let dav = Arc::new(Mutex::new(Dav {
            plain,
            ..Dav::default()
        }));
        {
            let mut d = dav.lock().unwrap();
            d.put("a/one.txt", "1", "one");
            d.put("b/c/two.txt", "2", "two");
        }
        let url = serve(dav.clone());
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        let mut engine = SyncEngine::open(&mirror, &tmp.path().join("state.db")).unwrap();
        let creds = Some(("me".to_string(), "s3cret".to_string()));
        let mut source = WebDavSource::new("cloud", &url, CurlTransport::new(creds)).unwrap();
        engine.sync(&mut source, &no_sleep()).unwrap();
        let full_walk = std::mem::take(&mut dav.lock().unwrap().propfinds);
        assert_eq!(full_walk, 4, "root, a/, b/, b/c/");

        let r = engine.sync(&mut source, &no_sleep()).unwrap();
        let expected = if plain { full_walk } else { 1 };
        assert_eq!(
            std::mem::take(&mut dav.lock().unwrap().propfinds),
            expected,
            "plain={plain}"
        );
        assert_eq!((r.created, r.updated, r.deleted), (0, 0, 0));

        // A change deep down changes the root ETag: walk again.
        dav.lock().unwrap().put("b/c/two.txt", "2", "two, edited");
        let r = engine.sync(&mut source, &no_sleep()).unwrap();
        assert_eq!(r.updated, 1, "plain={plain}: {r:?}");
        assert_eq!(
            std::fs::read_to_string(mirror.join("b/c/two.txt")).unwrap(),
            "two, edited"
        );
    }
}

#[test]
fn hrefs_match_the_base_whatever_their_percent_encoding() {
    let source = WebDavSource::new(
        "cloud",
        "https://cloud.example.com/dav/caf%c3%a9/",
        CurlTransport::new(None),
    )
    .unwrap();
    // The server answers with upper-case escapes, or none at all.
    for href in [
        "/dav/caf%C3%A9/notes/a%20b.md",
        "https://cloud.example.com/dav/caf\u{e9}/notes/a%20b.md",
        "/dav/caf%c3%a9/notes/a b.md",
        "/dav/cafe%CC%81/notes/a%20b.md", // NFD: e + combining acute
    ] {
        assert_eq!(
            source.relative(href).as_deref(),
            Some("notes/a b.md"),
            "{href}"
        );
    }
    assert_eq!(
        source.relative("/dav/caf%C3%A9/"),
        None,
        "the collection itself"
    );
    assert_eq!(source.relative("/dav/caf%C3%A9"), None);
    assert_eq!(source.relative("/dav/cafe/x.md"), None, "outside the base");
}
