use std::collections::VecDeque;
use std::sync::Mutex;

use super::super::{SyncEngine, SyncOptions};
use super::*;

/// Runs before each request is answered.
type Hook = Box<dyn Fn(&HttpRequest)>;

/// Answers requests from a queue and records them. `on_send` runs first
/// (a token refresher racing the sync, say).
#[derive(Default)]
struct Fake {
    responses: Mutex<VecDeque<HttpResponse>>,
    requests: Mutex<Vec<HttpRequest>>,
    on_send: Option<Hook>,
}

impl Fake {
    fn reply(&self, status: u16, body: &str) {
        self.responses.lock().unwrap().push_back(HttpResponse {
            status,
            headers: vec![("retry-after".into(), "3".into())],
            body: body.as_bytes().to_vec(),
        });
    }
}

impl HttpTransport for &Fake {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, SourceError> {
        if let Some(hook) = &self.on_send {
            hook(req);
        }
        self.requests.lock().unwrap().push(req.clone());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| SourceError::Other(anyhow!("unexpected request {}", req.url)))
    }
}

fn header<'a>(req: &'a HttpRequest, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn source(fake: &Fake, token: BearerToken) -> DropboxSource<&Fake> {
    DropboxSource::new("db", "/Notes/", token, fake).with_urls("https://api", "https://content")
}

const LISTING: &str = r#"{"entries": [
  {".tag": "folder", "name": "Notes", "path_lower": "/notes", "path_display": "/Notes", "id": "id:1"},
  {".tag": "file", "name": "Plan.md", "path_lower": "/notes/plan.md", "path_display": "/Notes/Plan.md",
   "id": "id:2", "rev": "a1c10ce0dd78", "size": 5, "server_modified": "2026-12-18T10:00:00Z"},
  {".tag": "file", "name": "x.txt", "path_lower": "/notes/sub/x.txt", "path_display": "/Notes/Sub/x.txt",
   "id": "id:3", "rev": "a1c10ce0dd79", "size": 3, "server_modified": "2026-12-18T10:00:01Z"},
  {".tag": "file", "name": "other.md", "path_lower": "/notesold/other.md", "path_display": "/NotesOld/other.md",
   "id": "id:4", "rev": "a1c10ce0dd7a", "size": 1}
], "cursor": "c1", "has_more": false}"#;

#[test]
fn lists_then_follows_the_cursor_downloading_by_revision() {
    let fake = Fake::default();
    let mut src = source(&fake, BearerToken::Fixed("sl.token".into()));
    let dir = tempfile::tempdir().unwrap();
    let mirror = dir.path().join("mirror");
    let mut engine = SyncEngine::open(&mirror, &dir.path().join("state.db")).unwrap();

    fake.reply(200, LISTING);
    fake.reply(200, "draft");
    fake.reply(200, "sub");
    let r = engine.sync(&mut src, &SyncOptions::default()).unwrap();
    assert_eq!(r.created, 2, "{r:?}");
    assert_eq!(
        std::fs::read_to_string(mirror.join("Plan.md")).unwrap(),
        "draft"
    );
    assert_eq!(
        std::fs::read_to_string(mirror.join("Sub/x.txt")).unwrap(),
        "sub"
    );
    assert!(
        !mirror.join("other.md").exists(),
        "a sibling folder is not inside /Notes"
    );
    // The Dropbox rev is logged as the source revision (no author in the API).
    let file = crate::sources::revisions::mirrored_file_at(
        "notes",
        "dropbox",
        &mirror,
        &dir.path().join("state.db"),
        &mirror.join("Plan.md"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(file.revisions[0].revision.as_deref(), Some("a1c10ce0dd78"));
    assert_eq!(file.revisions[0].author, None);
    {
        let reqs = fake.requests.lock().unwrap();
        assert_eq!(reqs[0].url, "https://api/files/list_folder");
        let body: serde_json::Value =
            serde_json::from_str(reqs[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["path"], "/notes");
        assert_eq!(body["recursive"], true);
        assert_eq!(header(&reqs[0], "authorization"), Some("Bearer sl.token"));
        assert_eq!(reqs[1].url, "https://content/files/download");
        assert_eq!(
            header(&reqs[1], "dropbox-api-arg"),
            Some(r#"{"path":"rev:a1c10ce0dd78"}"#)
        );
        assert!(reqs[1].body.is_none());
    }

    // Plan.md changed; the Sub folder was deleted (its files are not listed
    // one by one, and the entry does not say it was a folder).
    fake.reply(
        200,
        r#"{"entries": [
          {".tag": "file", "name": "Plan.md", "path_lower": "/notes/plan.md", "path_display": "/Notes/Plan.md",
           "rev": "b2", "size": 5},
          {".tag": "deleted", "name": "Sub", "path_lower": "/notes/sub", "path_display": "/Notes/Sub"}
        ], "cursor": "c2", "has_more": false}"#,
    );
    fake.reply(200, "final");
    let r = engine.sync(&mut src, &SyncOptions::default()).unwrap();
    assert_eq!((r.updated, r.deleted), (1, 1), "{r:?}");
    assert_eq!(
        std::fs::read_to_string(mirror.join("Plan.md")).unwrap(),
        "final"
    );
    assert!(!mirror.join("Sub").exists());
    let reqs = fake.requests.lock().unwrap();
    assert_eq!(reqs[3].url, "https://api/files/list_folder/continue");
    assert_eq!(reqs[3].body.as_deref(), Some(r#"{"cursor":"c1"}"#));
}

#[test]
fn reset_cursors_auth_and_throttling_map_to_source_errors() {
    let fake = Fake::default();
    let mut src = source(&fake, BearerToken::Fixed("t".into()));
    fake.reply(
        409,
        r#"{"error_summary": "reset/..", "error": {".tag": "reset"}}"#,
    );
    assert!(matches!(
        src.changes(Some("old")),
        Err(SourceError::CursorExpired)
    ));
    fake.reply(409, r#"{"error_summary": "path/not_found/.."}"#);
    let err = src.changes(None).err().unwrap().to_string();
    assert!(err.contains("path/not_found"), "{err}");
    fake.reply(401, r#"{"error_summary": "expired_access_token/.."}"#);
    assert!(
        matches!(src.changes(None), Err(SourceError::Auth(m)) if m.contains("expired_access_token"))
    );
    fake.reply(429, r#"{"error_summary": "too_many_requests/.."}"#);
    assert!(matches!(
        src.changes(None),
        Err(SourceError::RateLimited { retry_after: Some(d) }) if d.as_secs() == 3
    ));
    assert_eq!(
        fake.requests.lock().unwrap().len(),
        4,
        "a fixed token is not retried"
    );
}

#[test]
fn an_expired_token_file_is_reread_once() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("token");
    std::fs::write(&file, "old").unwrap();
    // The refresher writes a new token while the request with the old one
    // is in flight.
    let refreshed = file.clone();
    let fake = Fake {
        on_send: Some(Box::new(move |req| {
            if header(req, "authorization") == Some("Bearer old") {
                std::fs::write(&refreshed, r#"{"access_token": "new"}"#).unwrap();
            }
        })),
        ..Fake::default()
    };
    let mut src = source(&fake, BearerToken::File(file.clone()));
    fake.reply(401, r#"{"error_summary": "expired_access_token/"}"#);
    fake.reply(200, r#"{"entries": [], "cursor": "c", "has_more": false}"#);
    assert!(src.changes(None).is_ok());
    let auth: Vec<_> = fake
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| header(r, "authorization").unwrap().to_string())
        .collect();
    assert_eq!(auth, ["Bearer old", "Bearer new"]);

    // Still rejected after the re-read: an auth error, not a loop.
    fake.reply(401, "{}");
    fake.reply(401, "{}");
    assert!(matches!(src.changes(None), Err(SourceError::Auth(_))));
    assert_eq!(fake.requests.lock().unwrap().len(), 4);
}

#[test]
fn whole_dropbox_root_and_paths() {
    let fake = Fake::default();
    let all = DropboxSource::new("db", "", BearerToken::Fixed("t".into()), &fake);
    assert_eq!(
        all.relative("/a/b.md", "/A/b.md").as_deref(),
        Some("A/b.md")
    );
    let notes = DropboxSource::new("db", "Notes", BearerToken::Fixed("t".into()), &fake);
    assert_eq!(notes.root, "/notes");
    assert_eq!(notes.relative("/notes", "/Notes"), None, "the root itself");
}

#[test]
fn a_deleted_cursor_folder_relists_instead_of_failing_forever() {
    let fake = Fake::default();
    let mut src = source(&fake, BearerToken::Fixed("t".into()));
    fake.reply(409, r#"{"error_summary": "path/not_found/.."}"#);
    assert!(matches!(
        src.changes(Some("c1")),
        Err(SourceError::CursorExpired)
    ));
}

#[test]
fn a_revision_gone_since_the_listing_falls_back_to_the_path_or_is_dropped() {
    let fake = Fake::default();
    let mut src = source(&fake, BearerToken::Fixed("t".into()));
    let dir = tempfile::tempdir().unwrap();
    let mirror = dir.path().join("mirror");
    let mut engine = SyncEngine::open(&mirror, &dir.path().join("state.db")).unwrap();
    fake.reply(200, r#"{"entries": [], "cursor": "c1", "has_more": false}"#);
    engine.sync(&mut src, &SyncOptions::default()).unwrap();

    // A delta lists two files whose listed revisions are already gone: one
    // was edited again (its path still downloads), one was deleted.
    fake.reply(
        200,
        r#"{"entries": [
          {".tag": "file", "path_lower": "/notes/é.md", "path_display": "/Notes/é.md", "rev": "r1"},
          {".tag": "file", "path_lower": "/notes/gone.md", "path_display": "/Notes/gone.md", "rev": "r2"}
        ], "cursor": "c2", "has_more": false}"#,
    );
    fake.reply(409, r#"{"error_summary": "path/not_found/"}"#);
    fake.reply(200, "newer");
    fake.reply(409, r#"{"error_summary": "path/not_found/"}"#);
    fake.reply(409, r#"{"error_summary": "path/not_found/"}"#);
    let r = engine.sync(&mut src, &SyncOptions::default()).unwrap();
    assert_eq!(r.created, 1, "{r:?}");
    assert_eq!(
        std::fs::read_to_string(mirror.join("é.md")).unwrap(),
        "newer"
    );
    assert_eq!(r.skipped.len(), 1, "{r:?}");
    assert!(r.skipped[0].contains("gone.md"));
    let reqs = fake.requests.lock().unwrap();
    assert_eq!(
        header(&reqs[2], "dropbox-api-arg"),
        Some(r#"{"path":"rev:r1"}"#)
    );
    assert_eq!(
        header(&reqs[3], "dropbox-api-arg"),
        Some("{\"path\":\"/notes/\\u00e9.md\"}")
    );
    drop(reqs);

    // The cursor moved on: the next sync continues from c2.
    fake.reply(200, r#"{"entries": [], "cursor": "c3", "has_more": false}"#);
    engine.sync(&mut src, &SyncOptions::default()).unwrap();
    let reqs = fake.requests.lock().unwrap();
    assert_eq!(
        reqs.last().unwrap().body.as_deref(),
        Some(r#"{"cursor":"c2"}"#)
    );
}

#[test]
fn deletes_come_first_within_a_page() {
    let fake = Fake::default();
    let mut src = source(&fake, BearerToken::Fixed("t".into()));
    fake.reply(
        200,
        r#"{"entries": [
          {".tag": "file", "path_lower": "/notes/x", "path_display": "/Notes/x", "rev": "r1"},
          {".tag": "deleted", "path_lower": "/notes/x", "path_display": "/Notes/x"}
        ], "cursor": "c2", "has_more": true}"#,
    );
    let page = src.changes(Some("c1")).unwrap();
    assert!(matches!(page.changes[0], Change::DeleteTree { .. }));
    assert!(matches!(page.changes[1], Change::Upsert(_)));
    assert!(page.has_more && !page.snapshot);
}

#[test]
fn lowercasing_and_header_escaping_follow_dropbox() {
    assert_eq!(lower("/ΑΣ"), "/ασ", "per character: no final-sigma rule");
    let fake = Fake::default();
    let src = DropboxSource::new("db", "/ΝΟΤΕΣ", BearerToken::Fixed("t".into()), &fake);
    assert_eq!(src.root, "/νοτεσ");
    assert_eq!(
        src.relative("/νοτεσ/a.md", "/ΝΟΤΕΣ/a.md").as_deref(),
        Some("a.md")
    );
    let arg = header_safe_json(&serde_json::json!({"path": "/Ü \u{7f}😀"}));
    assert_eq!(arg, "{\"path\":\"/\\u00dc \\u007f\\ud83d\\ude00\"}");
}
