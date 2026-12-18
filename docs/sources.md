# Change sources

Files that agents and people change do not all live on the local disk: git
remotes, S3 buckets, Google Drive, Dropbox, OneDrive, Nextcloud. A change
source brings such a place into Organon incrementally, so the same graph,
search and history work on it.

## Design

```text
ChangeSource ──changes(cursor)──▶ SyncEngine ──writes──▶ mirror dir ──▶ watcher + indexer
     ▲            fetch(object)        │
     └──────────────────────────────────┘ state.db: cursor, key → path/version/hash
```

- **`ChangeSource` trait** (`crates/organon-core/src/sources/mod.rs`):
  `changes(cursor) -> ChangePage` and `fetch(object) -> bytes`. A page holds
  `Upsert`, `Rename` and `Delete` changes, the next cursor, `has_more`, and
  `snapshot` (the pages list everything rather than a delta).
- **Mirror directory.** The engine writes files under one directory per source
  (default `~/.organon/sources/<name>/files`). The watcher and indexer need no
  changes: add the mirror to `[watch].roots` or run `organon watch` on it.
  Remote content reaches the index through the same ignore and sensitive-file
  rules as local files.
- **State** (`state.db` per source): the cursor, and for each remote key the
  mirrored path, version and SHA-256 of the bytes written.
- **Revisions.** Each version written to the mirror is also logged (the 50
  newest per key): content hash, source revision and author where the source
  reports them, and the sync time. Git: the newest commit touching the file
  in the synced range (at most 5,000 commits back), with merges credited
  only for files they changed relative to every parent (conflict
  resolutions), and the commit time. Author names are cut to 100 characters
  without control characters; they are remote text, not instructions.
  Files mirrored before revisions were logged get one entry on their next
  listing (a full listing, or a delta that touches them). History events store the hash of the file they saw, so MCP
  `get_history` marks each event in a mirror with `source_revision` and
  `source_author`, and `prepare_edit` adds `source` and a warning that a sync
  replaces local edits. WebDAV and S3 list no author, so their entries carry
  only the version and times.
- **Identity.** The remote key (Drive file id, Graph item id, `oc:fileid`, S3
  key, git path) is the identity. When a key shows up at a new path, the
  engine moves the mirrored file instead of deleting and re-creating it; the
  watcher sees a rename and the entity keeps its UUID and history.
  Path-keyed sources (git, Dropbox) report moves as `Rename { from_key, … }`.
  A move with an unchanged version is not downloaded again.
- **Cursor.** Saved only after the last page of a sync. An interrupted sync
  repeats pages; applying a change twice is harmless. An expired cursor
  (`SourceError::CursorExpired`: Graph 410, Dropbox `reset`) triggers one full
  listing; after a snapshot, mirrored objects that were not listed are deleted.
- **Conflicts.** The source wins; local edits are never lost. A mirrored file
  whose hash differs from what the engine wrote is copied to
  `<name>.conflict-<unix time>` before the remote version replaces it, and is
  left in place (not deleted) when the remote object is deleted. Every case is
  listed in `SyncReport.conflicts`. The remote version is downloaded before
  any copy is made, so a failed download leaves no copy behind, and a local
  file that already holds the new content is no conflict. Unsafe paths
  (absolute, `..`) are skipped and listed in `SyncReport.skipped`.
- **Path clashes.** A change whose path another object still holds is retried
  at the end of the sync, after the deletes and moves that may free it.
  Still taken then (two objects claiming one path, or two objects swapping
  paths), it is skipped and listed in `SyncReport.skipped`; the next sync
  tries again.
- **Known limits.** On a case-insensitive filesystem (macOS, Windows) two
  remote paths that differ only in case land on one file; the later write
  wins and both keys point at it. Mirrored files are written without exec
  bits or symlinks: the mirror is for reading and indexing, not running.
- **Rate limits.** `SourceError::RateLimited { retry_after }` is retried up to
  5 times per call, waiting `Retry-After` or exponential backoff, capped at
  60 s. Giving up leaves the old cursor, so the next run resumes.
- **Auth.** Credentials come from the environment, named in config (for
  example `token_env = "ORGANON_NEXTCLOUD_TOKEN"`); config files never hold
  secrets. `SourceError::Auth` stops the sync without retrying.
- **Writes are atomic**: a temporary file in the same directory, then rename,
  so the watcher never indexes half a file.

## Usage

```toml
# ~/.organon/config.toml
[[sources]]
name = "upstream"            # letters, digits, - and _
kind = "git"
repo = "/home/me/code/project"
rev = "origin/main"          # default HEAD
fetch = "origin"             # optional: git fetch before each sync

[[sources]]
name = "notes"
kind = "webdav"
url = "https://cloud.example.com/remote.php/dav/files/me/notes/"
user = "me"
password_env = "ORGANON_NOTES_PASSWORD"   # app password, read from the environment
# mirror = "/abs/path"       # default ~/.organon/sources/<name>/files
sync_interval_secs = 300     # optional (at least 60): `organon watch` keeps it in sync
# max_delete_percent = 50    # default 50; see "Mass-delete guard" below

[[sources]]
name = "reports"
kind = "s3"
url = "https://my-bucket.s3.eu-central-1.amazonaws.com"   # or https://minio.local:9000/my-bucket
prefix = "reports/"          # optional
region = "eu-central-1"      # default us-east-1; "auto" for Cloudflare R2
access_key_env = "ORGANON_S3_KEY_ID"
secret_key_env = "ORGANON_S3_SECRET"

[[sources]]
name = "dropbox"
kind = "dropbox"
path = "/Notes"              # default: the whole Dropbox
token_file = "/run/secrets/dropbox-token"   # re-read on every request
# token_env = "ORGANON_DROPBOX_TOKEN"       # or a fixed token
```

```bash
organon source list
organon source sync            # all sources; or: organon source sync notes --json
organon source status          # how the last sync of each source ended
organon watch ~/.organon/sources/notes/files   # index a mirror like any directory
```

**OAuth tokens (Dropbox; Drive and OneDrive next).** Organon runs no OAuth
flow and stores no refresh token. `token_file` names a file holding the
access token, or OAuth token JSON with an `access_token` field (the format
`rclone config` writes); something else keeps it fresh, such as a cron job
or a Kubernetes secret. The file is re-read before every request, and once
more when the provider rejects the token as expired. `token_env` reads a
fixed token once; Dropbox access tokens expire after a few hours, so it
suits short runs only.

WebDAV, S3 and Dropbox sources need `curl` on `PATH`; S3 needs a curl with
`--aws-sigv4` (tested with 7.88; an older curl fails with an unknown-option
error rather than sending the keys unsigned). curl runs with `-q`, so
`~/.curlrc` does not apply; set proxies with the usual `https_proxy`
variables. A WebDAV source with a password must use `https://` (Basic auth
over plain HTTP is readable on the network); only `localhost`, `127.x` and
`[::1]` may use `http://`. Responses over 128 MiB are refused. A sync that
fails for one source still syncs the others and exits non-zero.

In a full listing (WebDAV, S3), an object that cannot be downloaded or written
(an archived S3 object, a key denied by policy, a file where a directory must
go) is reported under `skipped` and retried next time; the rest is synced.
Objects larger than 100 MiB are skipped. Credential and rate-limit errors
stop the sync, as does any error in a delta (git), whose cursor must not move
past a change that was not applied.

One sync per source runs at a time: a sync holds `state.lock` next to the
source's `state.db`, and a second one (`organon source sync` while a watcher
syncs) fails at once with "another sync of this source is running" and can
be retried. On a case-insensitive file system (macOS, Windows), objects whose
paths differ only in ASCII case (`README.md`, `readme.md`) would share one
file: the first is mirrored, the others are reported under `skipped`.

### Mass-delete guard

A full listing (WebDAV, S3) deletes mirrored files whose objects it no longer
lists. A wrong `prefix`, an emptied bucket or a proxy that changes the URL
path would make that every file, so the sync holds the deletes back when:

- the listing has no objects at all while the mirror has files, or
- the mirror has at least 10 files and more than `max_delete_percent` of them
  (default 50) would go.

Everything else in the sync is applied. The held deletes are logged, shown by
`organon source sync` and `organon source status` (`held_deletes` and
`held_reason` in `--json`). Such a sync keeps its old cursor, so the next one
lists everything again and holds them again. When the deletes are real, apply
them once with `organon source sync <name> --allow-mass-delete`.
`organon source status` also shows a sync that failed, setup errors such as a
missing secret included.

WebDAV hrefs are compared with the configured `url` after percent-decoding and
Unicode NFC, so `%C3%A9`, `%c3%a9`, `é` and `e` plus a combining accent are the
same path; file names keep the server's spelling.

With `sync_interval_secs`, `organon watch` syncs the source itself: once
before its initial scan, then every interval. It only syncs sources whose
mirror is inside a directory it watches (others are listed and skipped), so
each sync is indexed and one watcher owns each source. A failed sync is logged
and retried on the next tick.

## Providers

| Source | Change feed | Cursor | Version | Identity | Status |
|---|---|---|---|---|---|
| Git repository / remote | `git diff --raw -z -M <cursor> <rev>` after `git fetch` | commit id | blob id | path (renames via `-M`) | `GitSource` |
| WebDAV / Nextcloud | `PROPFIND` walk (snapshot); RFC 6578 `sync-collection` where supported | listing marker / sync token | `getetag` | href; `oc:fileid` on Nextcloud | `WebDavSource` (snapshot walk) |
| S3-compatible | `ListObjectsV2` pages (snapshot); S3 Event Notifications via SQS for push | continuation token per page | `ETag` | key | `S3Source` (snapshot listing, SigV4 via curl) |
| Google Drive | `changes.list` from `changes.getStartPageToken` | `newStartPageToken` | `md5Checksum` / `version` | file id | plan |
| Dropbox | `list_folder` (recursive) + `list_folder/continue`, `longpoll` for push | cursor | `rev` | `path_lower` | `DropboxSource` (deltas via cursor) |
| OneDrive / SharePoint | Graph `delta` | `@odata.deltaLink` | `cTag` / `eTag` | item id | plan |
| Network shares (SMB, NFS) | mounted: the normal watcher; inotify may miss remote writes, so rely on `[watch].reconcile_interval_secs` | — | mtime + size | path | works today via mount |

Notes per provider, from their docs:

- **Git.** The cursor is the last synced commit. `git diff --raw -z -M`
  gives adds, modifications, deletes and renames between two commits, with
  blob ids; `git cat-file blob <id>` fetches bytes. A force-pushed remote can
  make the cursor unreachable: `git cat-file -e <cursor>^{commit}` failing
  means `CursorExpired`, and the engine takes a fresh snapshot. Deletes are
  applied before renames and writes, so a directory replaced by a file
  syncs. git runs with prompts off (`GIT_TERMINAL_PROMPT=0`, ssh
  `BatchMode=yes`): missing credentials fail as an auth error instead of
  hanging. Known limits: one `git cat-file` process per changed file, and
  non-UTF-8 path names are mirrored lossily.
- **WebDAV / Nextcloud.** `PROPFIND` with `Depth: 1` per collection (many
  servers refuse `Depth: infinity`), reading `getetag`, `getcontentlength`,
  `getlastmodified`, `resourcetype` and, on Nextcloud, `oc:fileid` (stable
  across renames). Collection ETags change when anything below changes, so an
  unchanged collection ETag lets the walk skip that subtree. `WebDavSource`
  keeps the root ETag in its cursor on servers that report `oc:fileid`
  (Nextcloud, ownCloud): an unchanged root ends the sync after one request;
  other servers are walked every time. RFC 6578
  `sync-collection` gives real deltas where the server supports it; it
  reports removed members as 404 and truncation as 507.
  ([RFC 6578](https://www.rfc-editor.org/rfc/rfc6578.html),
  [Nextcloud WebDAV](https://docs.nextcloud.com/server/stable/developer_manual/client_apis/WebDAV/basic.html))
- **S3.** `ListObjectsV2` returns up to 1 000 keys per page with an opaque
  `NextContinuationToken`; there is no delta API, so each sync is a snapshot
  compared by `ETag`. The ETag changes with content, but is not an MD5 for
  multipart or SSE-KMS uploads: compare it as an opaque version only. Push
  notifications go to SQS/SNS/EventBridge, at least once.
  ([ListObjectsV2](https://docs.aws.amazon.com/AmazonS3/latest/API/API_ListObjectsV2.html),
  [ETag](https://docs.aws.amazon.com/AmazonS3/latest/API/API_Object.html),
  [events](https://docs.aws.amazon.com/AmazonS3/latest/userguide/EventNotifications.html))
  `S3Source` signs with `curl --aws-sigv4 aws:amz:<region>:s3` (keys on curl's
  stdin), so AWS, MinIO, R2 (`region = "auto"`), B2 and Wasabi work with the
  bucket URL in either style. Directory placeholder keys (`dir/`) are skipped.
  Objects in Glacier or Deep Archive fail with `InvalidObjectState` until
  restored and show up as skipped; a mirrored copy stays in place.
  Temporary STS credentials (session tokens) are not supported yet.
  ([curl --aws-sigv4](https://curl.se/docs/manpage.html#--aws-sigv4))
  CI repeats this weekly (`sources-rclone.yml`, `tests/rclone_sources.py`).
  Checked against a real SigV4 server, `rclone serve s3` (rclone v1.76.1;
  MinIO no longer ships binaries):

  ```bash
  rclone serve s3 --addr 127.0.0.1:9123 --auth-key KEY,SECRET \
    --dir-cache-time 0s ./data        # ./data/<bucket>/...
  # [[sources]] kind = "s3", url = "http://127.0.0.1:9123/<bucket>"
  ```

  Results: a key with spaces and `+`; 1,103 keys in two pages; updates and
  deletes; a no-op sync; `prefix`; a wrong secret giving
  `authentication failed: HTTP 403 SignatureDoesNotMatch`.
- **Google Drive.** Start from `changes.getStartPageToken`, page
  `changes.list` with `nextPageToken`, store `newStartPageToken` from the last
  page. 403 `userRateLimitExceeded` / `rateLimitExceeded` and 429 mean back off.
  Google Docs have no bytes to download; export them as text.
  ([changes](https://developers.google.com/workspace/drive/api/guides/manage-changes),
  [errors](https://developers.google.com/workspace/drive/api/guides/handle-errors))
- **Dropbox.** `list_folder` then `list_folder/continue` until `has_more` is
  false; an expired cursor returns 409 `reset`. `get_latest_cursor` starts
  without a full listing; `list_folder/longpoll` waits for changes.
  ([detecting changes](https://docs.dropboxapi.com/dropbox-api/docs/detecting-changes))
  `DropboxSource` lists the folder recursively once, then follows the cursor
  (only changes). Keys are `path_lower`: a deleted entry does not say
  whether it was a file or a folder, so it removes that key and every key
  below it (`Change::DeleteTree`); a rename arrives as a delete and a new
  file and is downloaded again. Deletes are applied before the other
  changes of a page. Files are fetched with `files/download` and path
  `rev:<rev>`, so the bytes match the listed version. A revision gone since
  the listing falls back to the current file at its path (a later page
  lists its new revision); a file deleted meanwhile is dropped and listed
  under `skipped` (`SourceError::Gone`), so a delta never fails on it
  forever. 409 `reset`, and a 409 `path` error on `continue` (the mirrored
  folder was deleted or moved), take a full listing; 401, 403 and 429 map
  to auth and rate-limit errors. Paths are lowercased per character, as
  Dropbox does, and the `Dropbox-API-Arg` header escapes non-ASCII. Not checked against
  the real API yet (no account here); the tests use a fake transport.
- **OneDrive / SharePoint.** Follow `@odata.nextLink` to the final
  `@odata.deltaLink`; deleted items carry a `deleted` facet; a stale token
  returns 410. Items may repeat (the last one wins) and paths may be missing,
  so track items by id. 429 comes with `Retry-After`.
  ([delta](https://learn.microsoft.com/en-us/graph/api/driveitem-delta),
  [throttling](https://learn.microsoft.com/en-us/graph/throttling))

## Roadmap

1. Engine, trait and state (this change).
2. Git adapter: mirror a branch or remote without checking it out (done).
3. WebDAV / Nextcloud adapter over `curl`, tested against a fake server (done).
   An unchanged Nextcloud root ends a sync after one request (done). Next:
   skip unchanged subtrees (needs the previous listing); RFC 6578 deltas.
4. `[[sources]]` config and `organon source sync <name>` (done);
   `organon watch` syncs sources with `sync_interval_secs` (done).
5. Change history from sources: the remote author and commit/revision of
   each synced version, matched to history events by content hash (done for
   git; WebDAV and S3 report no author; Dropbox next, with `rev`).
6. S3-compatible adapter (done). Dropbox adapter and the token file shared
   by OAuth sources (done). Drive and OneDrive next; OneDrive's delta omits
   item paths, so it must keep a folder map between syncs.

Open question for the owner: should agent writes to a mirror ever be pushed
back to the source? This design is read-only (the source wins) because a
two-way sync needs per-provider conflict rules and write credentials.
