use organon_core::{
    entity::{Entity, LifecycleState},
    graph::{FindFilter, Graph, RenameOutcome},
};
use tempfile::NamedTempFile;

fn temp_graph() -> (Graph, NamedTempFile) {
    let f = NamedTempFile::new().unwrap();
    let g = Graph::open(f.path().to_str().unwrap()).unwrap();
    (g, f)
}

#[test]
fn archived_history_is_opt_in_and_survives_rename() {
    let (graph, db) = temp_graph();
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old.txt");
    std::fs::write(&old, "before\n").unwrap();
    let old = std::fs::canonicalize(&old).unwrap();
    let new = old.parent().unwrap().join("new.txt");
    graph
        .upsert(&Entity::from_path(old.to_str().unwrap()).unwrap())
        .unwrap();
    std::fs::write(&old, "after\n").unwrap();
    graph
        .upsert(&Entity::from_path(old.to_str().unwrap()).unwrap())
        .unwrap();

    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute("UPDATE entity_history SET recorded_at = 1", [])
        .unwrap();
    assert_eq!(graph.archive_history_before(2).unwrap(), 2);
    assert_eq!(graph.archive_history_before(2).unwrap(), 0);
    assert!(graph
        .get_history(old.to_str().unwrap(), 10)
        .unwrap()
        .is_empty());
    let archived = graph
        .get_history_with_archive(old.to_str().unwrap(), 10, true)
        .unwrap();
    assert_eq!(archived.len(), 2);
    assert!(archived.iter().all(|entry| entry.archived));
    assert_eq!(archived[0].text_change.as_ref().unwrap().before, "before\n");
    let stats = graph.history_storage_stats().unwrap();
    assert_eq!((stats.active_entries, stats.archive_entries), (0, 2));
    assert!(stats.archive_bytes > 0);

    std::fs::rename(&old, &new).unwrap();
    graph
        .rename_entity(old.to_str().unwrap(), new.to_str().unwrap())
        .unwrap();
    let history = graph
        .get_history_with_archive(new.to_str().unwrap(), 10, true)
        .unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history.iter().filter(|entry| entry.archived).count(), 2);
    assert!(graph
        .get_history_with_archive(old.to_str().unwrap(), 10, true)
        .unwrap()
        .is_empty());
}

#[test]
fn text_history_groups_quick_edits_from_original_content() {
    let (graph, _db) = temp_graph();
    let file = NamedTempFile::new().unwrap();
    let path = std::fs::canonicalize(file.path()).unwrap();
    std::fs::write(file.path(), "first\nold\n").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();
    std::fs::write(file.path(), "first\nnew\n").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();
    std::fs::write(file.path(), "first\nfinal\n").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();

    let history = graph.get_history(path.to_str().unwrap(), 20).unwrap();
    let changes: Vec<_> = history
        .iter()
        .filter(|entry| entry.event == "modified")
        .collect();
    assert_eq!(changes.len(), 1);
    let detail = changes[0].text_change.as_ref().unwrap();
    assert_eq!(detail.start_line, 2);
    assert_eq!(detail.before, "old\n");
    assert_eq!(detail.after, "final\n");
    assert!(!changes[0].observation_gap);
}

#[test]
fn scanned_change_marks_gap_and_binary_change_has_no_text() {
    let (graph, _db) = temp_graph();
    let file = NamedTempFile::new().unwrap();
    let path = std::fs::canonicalize(file.path()).unwrap();
    std::fs::write(file.path(), b"\0old").unwrap();
    graph
        .upsert_scanned(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();
    std::fs::write(file.path(), b"\0new").unwrap();
    graph
        .upsert_scanned(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();

    let history = graph.get_history(path.to_str().unwrap(), 20).unwrap();
    let modified = history
        .iter()
        .find(|entry| entry.event == "modified")
        .unwrap();
    assert!(modified.text_change.is_none());
    assert!(modified.observation_gap);
    assert_eq!(
        modified.detail_status.as_deref(),
        Some("binary_or_unavailable")
    );
}

#[test]
fn text_snapshot_follows_rename() {
    let (graph, _db) = temp_graph();
    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    let old_path = root.join("old.txt");
    let new_path = root.join("new.txt");
    std::fs::write(&old_path, "before\n").unwrap();
    graph
        .upsert(&Entity::from_path(old_path.to_str().unwrap()).unwrap())
        .unwrap();
    std::fs::rename(&old_path, &new_path).unwrap();
    graph
        .rename_entity(old_path.to_str().unwrap(), new_path.to_str().unwrap())
        .unwrap();
    std::fs::write(&new_path, "after\n").unwrap();
    graph
        .upsert(&Entity::from_path(new_path.to_str().unwrap()).unwrap())
        .unwrap();

    let history = graph.get_history(new_path.to_str().unwrap(), 20).unwrap();
    let modified = history
        .iter()
        .find(|entry| entry.event == "modified")
        .unwrap();
    let detail = modified.text_change.as_ref().unwrap();
    assert_eq!(detail.before, "before\n");
    assert_eq!(detail.after, "after\n");
    assert!(history.iter().any(|entry| entry.event == "renamed"));
}

#[test]
fn edit_after_grouping_window_starts_new_episode() {
    let (graph, db) = temp_graph();
    let file = NamedTempFile::new().unwrap();
    let path = std::fs::canonicalize(file.path()).unwrap();
    std::fs::write(&path, "one\n").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();
    std::fs::write(&path, "two\n").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();
    let connection = rusqlite::Connection::open(db.path()).unwrap();
    connection
        .execute(
            "UPDATE entity_history SET recorded_at = recorded_at - 10 WHERE event = 'modified'",
            [],
        )
        .unwrap();
    std::fs::write(&path, "three\n").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();

    let history = graph.get_history(path.to_str().unwrap(), 20).unwrap();
    let changes: Vec<_> = history
        .iter()
        .filter(|entry| entry.event == "modified")
        .collect();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].text_change.as_ref().unwrap().before, "two\n");
    assert_eq!(changes[0].text_change.as_ref().unwrap().after, "three\n");
}

#[test]
fn secret_named_file_keeps_metadata_without_text() {
    let (graph, _db) = temp_graph();
    let directory = tempfile::tempdir().unwrap();
    let path = std::fs::canonicalize(directory.path())
        .unwrap()
        .join(".env");
    std::fs::write(&path, "SECRET=old\n").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();
    std::fs::write(&path, "SECRET=new\n").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();

    let history = graph.get_history(path.to_str().unwrap(), 20).unwrap();
    let modified = history
        .iter()
        .find(|entry| entry.event == "modified")
        .unwrap();
    assert!(modified.text_change.is_none());
    assert_eq!(
        modified.detail_status.as_deref(),
        Some("binary_or_unavailable")
    );
}

#[test]
fn binary_extension_does_not_capture_ascii_bytes() {
    let (graph, _db) = temp_graph();
    let directory = tempfile::tempdir().unwrap();
    let path = std::fs::canonicalize(directory.path())
        .unwrap()
        .join("photo.png");
    std::fs::write(&path, b"image-one").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();
    std::fs::write(&path, b"image-two").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();

    let history = graph.get_history(path.to_str().unwrap(), 20).unwrap();
    let modified = history
        .iter()
        .find(|entry| entry.event == "modified")
        .unwrap();
    assert!(modified.text_change.is_none());
}

#[test]
fn scan_backfills_missing_snapshot_before_first_edit() {
    let (graph, db) = temp_graph();
    let file = NamedTempFile::new().unwrap();
    let path = std::fs::canonicalize(file.path()).unwrap();
    std::fs::write(&path, "original\n").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();
    let connection = rusqlite::Connection::open(db.path()).unwrap();
    connection
        .execute("DELETE FROM file_snapshots", [])
        .unwrap();

    graph
        .upsert_scanned(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();
    std::fs::write(&path, "changed\n").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();

    let history = graph.get_history(path.to_str().unwrap(), 20).unwrap();
    let modified = history
        .iter()
        .find(|entry| entry.event == "modified")
        .unwrap();
    assert_eq!(modified.text_change.as_ref().unwrap().before, "original\n");
}

fn test_entity(path: &str) -> Entity {
    Entity {
        id: uuid::Uuid::new_v4().to_string(),
        path: path.to_string(),
        name: "test.rs".to_string(),
        extension: Some("rs".to_string()),
        size_bytes: 42,
        created_at: 1_000_000,
        modified_at: 1_000_000,
        accessed_at: 1_000_000,
        lifecycle: LifecycleState::Active,
        content_hash: Some("abc123".to_string()),
        summary: None,
        git_author: None,
    }
}

#[test]
fn upsert_and_get() {
    let (graph, _f) = temp_graph();
    let entity = test_entity("/tmp/test.rs");

    graph.upsert(&entity).unwrap();
    let got = graph.get_by_path("/tmp/test.rs").unwrap().unwrap();

    assert_eq!(got.path, "/tmp/test.rs");
    assert_eq!(got.lifecycle, LifecycleState::Active);
    assert_eq!(got.size_bytes, 42);
    assert_eq!(got.content_hash.as_deref(), Some("abc123"));
}

#[test]
fn get_missing_returns_none() {
    let (graph, _f) = temp_graph();
    let result = graph.get_by_path("/nonexistent").unwrap();
    assert!(result.is_none());
}

#[test]
fn upsert_is_idempotent() {
    let (graph, _f) = temp_graph();
    let entity = test_entity("/tmp/dup.rs");

    graph.upsert(&entity).unwrap();
    graph.upsert(&entity).unwrap();

    let all = graph.all().unwrap();
    assert_eq!(all.len(), 1);
}

#[test]
fn upsert_updates_existing() {
    let (graph, _f) = temp_graph();
    let mut entity = test_entity("/tmp/update.rs");
    graph.upsert(&entity).unwrap();

    entity.lifecycle = LifecycleState::Dormant;
    entity.size_bytes = 999;
    graph.upsert(&entity).unwrap();

    let got = graph.get_by_path("/tmp/update.rs").unwrap().unwrap();
    assert_eq!(got.lifecycle, LifecycleState::Dormant);
    assert_eq!(got.size_bytes, 999);
}

#[test]
fn delete_removes_entity() {
    let (graph, _f) = temp_graph();
    let entity = test_entity("/tmp/delete_me.rs");

    graph.upsert(&entity).unwrap();
    assert!(graph.get_by_path("/tmp/delete_me.rs").unwrap().is_some());

    graph.delete_by_path("/tmp/delete_me.rs").unwrap();
    assert!(graph.get_by_path("/tmp/delete_me.rs").unwrap().is_none());
}

#[test]
fn all_returns_all_entities() {
    let (graph, _f) = temp_graph();

    for i in 0..5 {
        graph
            .upsert(&test_entity(&format!("/tmp/file_{i}.rs")))
            .unwrap();
    }

    let all = graph.all().unwrap();
    assert_eq!(all.len(), 5);
}

#[test]
fn upsert_relation_and_get() {
    let (graph, _f) = temp_graph();

    graph.upsert_relation("/a.rs", "/b.rs", "mod").unwrap();

    let rels = graph.get_relations("/a.rs").unwrap();
    assert_eq!(rels.len(), 1);
    assert_eq!(rels[0].0, "/a.rs");
    assert_eq!(rels[0].1, "/b.rs");
    assert_eq!(rels[0].2, "mod");
}

#[test]
fn get_relations_by_target() {
    let (graph, _f) = temp_graph();

    graph.upsert_relation("/x.py", "/y.py", "imports").unwrap();

    // query by target — should still return the edge
    let rels = graph.get_relations("/y.py").unwrap();
    assert_eq!(rels.len(), 1);
    assert_eq!(rels[0].0, "/x.py");
}

#[test]
fn upsert_relation_idempotent() {
    let (graph, _f) = temp_graph();

    graph.upsert_relation("/a.rs", "/b.rs", "mod").unwrap();
    graph.upsert_relation("/a.rs", "/b.rs", "mod").unwrap(); // duplicate

    let rels = graph.get_relations("/a.rs").unwrap();
    assert_eq!(rels.len(), 1, "duplicate relation should be ignored");
}

#[test]
fn upsert_multiple_relations() {
    let (graph, _f) = temp_graph();

    graph
        .upsert_relation("/main.rs", "/graph.rs", "mod")
        .unwrap();
    graph
        .upsert_relation("/main.rs", "/scanner.rs", "mod")
        .unwrap();
    graph
        .upsert_relation("/main.rs", "/entity.rs", "mod")
        .unwrap();

    let rels = graph.get_relations("/main.rs").unwrap();
    assert_eq!(rels.len(), 3);
}

#[test]
fn get_relations_empty() {
    let (graph, _f) = temp_graph();
    let rels = graph.get_relations("/isolated.rs").unwrap();
    assert!(rels.is_empty());
}

#[test]
fn lifecycle_roundtrip_all_states() {
    let (graph, _f) = temp_graph();
    let states = [
        LifecycleState::Born,
        LifecycleState::Active,
        LifecycleState::Dormant,
        LifecycleState::Archived,
        LifecycleState::Dead,
    ];

    for state in &states {
        let mut e = test_entity("/tmp/lifecycle.rs");
        e.lifecycle = state.clone();
        graph.upsert(&e).unwrap();

        let got = graph.get_by_path("/tmp/lifecycle.rs").unwrap().unwrap();
        assert_eq!(&got.lifecycle, state);
    }
}

#[test]
fn find_filters_by_extension_and_size() {
    let (graph, _f) = temp_graph();

    let mut small_rs = test_entity("/tmp/small.rs");
    small_rs.modified_at = 100;
    small_rs.size_bytes = 10;

    let mut large_rs = test_entity("/tmp/large.rs");
    large_rs.modified_at = 200;
    large_rs.size_bytes = 5 * 1024 * 1024;

    let mut py = test_entity("/tmp/tool.py");
    py.name = "tool.py".to_string();
    py.extension = Some("py".to_string());
    py.modified_at = 300;

    graph.upsert(&small_rs).unwrap();
    graph.upsert(&large_rs).unwrap();
    graph.upsert(&py).unwrap();

    let results = graph
        .find(&FindFilter {
            extension: Some("rs".to_string()),
            larger_than: Some(1024),
            limit: 10,
            ..Default::default()
        })
        .unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].path, "/tmp/large.rs");
}

#[test]
fn find_filters_by_created_and_modified_after() {
    let (graph, _f) = temp_graph();

    let mut old = test_entity("/tmp/old.rs");
    old.created_at = 100;
    old.modified_at = 200;

    let mut fresh = test_entity("/tmp/fresh.rs");
    fresh.created_at = 500;
    fresh.modified_at = 600;

    graph.upsert(&old).unwrap();
    graph.upsert(&fresh).unwrap();

    let results = graph
        .find(&FindFilter {
            created_after: Some(300),
            modified_after: Some(400),
            limit: 10,
            ..Default::default()
        })
        .unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].path, "/tmp/fresh.rs");
}

#[test]
fn delete_dead_entities_removes_related_edges() {
    let (graph, _f) = temp_graph();

    let mut dead = test_entity("/tmp/dead.rs");
    dead.lifecycle = LifecycleState::Dead;
    let live = test_entity("/tmp/live.rs");

    graph.upsert(&dead).unwrap();
    graph.upsert(&live).unwrap();
    graph
        .upsert_relation("/tmp/dead.rs", "/tmp/live.rs", "imports")
        .unwrap();

    assert_eq!(graph.get_relations("/tmp/live.rs").unwrap().len(), 1);

    let deleted = graph.delete_dead_entities().unwrap();
    assert_eq!(deleted, 1);
    assert!(graph.get_by_path("/tmp/dead.rs").unwrap().is_none());
    assert!(graph.get_relations("/tmp/live.rs").unwrap().is_empty());
}

#[test]
fn delete_stale_relations_removes_orphans() {
    let (graph, _f) = temp_graph();

    graph
        .upsert_relation("/tmp/missing-a.rs", "/tmp/missing-b.rs", "imports")
        .unwrap();

    let stale = graph.stale_relations().unwrap();
    assert_eq!(stale.len(), 1);

    let deleted = graph.delete_stale_relations().unwrap();
    assert_eq!(deleted, 1);
    assert!(graph.stale_relations().unwrap().is_empty());
}

// ── rename_entity ──────────────────────────────────────────────────────────────

#[test]
fn rename_entity_updates_path() {
    let (graph, _f) = temp_graph();
    let mut e = test_entity("/tmp/old.rs");
    e.summary = Some("preserved summary".to_string());
    graph.upsert(&e).unwrap();

    let outcome = graph.rename_entity("/tmp/old.rs", "/tmp/new.rs").unwrap();
    assert_eq!(outcome, RenameOutcome::Renamed);

    assert!(graph.get_by_path("/tmp/old.rs").unwrap().is_none());
    let got = graph.get_by_path("/tmp/new.rs").unwrap().unwrap();
    assert_eq!(got.path, "/tmp/new.rs");
    assert_eq!(got.name, "new.rs");
    assert_eq!(got.extension.as_deref(), Some("rs"));
    assert_eq!(got.summary.as_deref(), Some("preserved summary"));
}

#[test]
fn rename_entity_preserves_id_and_lifecycle() {
    let (graph, _f) = temp_graph();
    let mut e = test_entity("/tmp/a.rs");
    e.lifecycle = LifecycleState::Dormant;
    graph.upsert(&e).unwrap();
    let original_id = graph.get_by_path("/tmp/a.rs").unwrap().unwrap().id;

    graph.rename_entity("/tmp/a.rs", "/tmp/b.rs").unwrap();

    let got = graph.get_by_path("/tmp/b.rs").unwrap().unwrap();
    assert_eq!(got.id, original_id, "id must not change on rename");
    assert_eq!(got.lifecycle, LifecycleState::Dormant);
}

#[test]
fn rename_entity_updates_outgoing_relations() {
    let (graph, _f) = temp_graph();
    graph.upsert(&test_entity("/tmp/src.rs")).unwrap();
    graph.upsert(&test_entity("/tmp/dep.rs")).unwrap();
    graph
        .upsert_relation("/tmp/src.rs", "/tmp/dep.rs", "mod")
        .unwrap();

    graph
        .rename_entity("/tmp/src.rs", "/tmp/renamed_src.rs")
        .unwrap();

    let rels = graph.get_relations("/tmp/renamed_src.rs").unwrap();
    assert_eq!(rels.len(), 1);
    assert_eq!(rels[0].0, "/tmp/renamed_src.rs");
    assert_eq!(rels[0].1, "/tmp/dep.rs");

    // old path must have no relations
    assert!(graph.get_relations("/tmp/src.rs").unwrap().is_empty());
}

#[test]
fn rename_entity_updates_incoming_relations() {
    let (graph, _f) = temp_graph();
    graph.upsert(&test_entity("/tmp/caller.rs")).unwrap();
    graph.upsert(&test_entity("/tmp/target.rs")).unwrap();
    graph
        .upsert_relation("/tmp/caller.rs", "/tmp/target.rs", "imports")
        .unwrap();

    graph
        .rename_entity("/tmp/target.rs", "/tmp/target_v2.rs")
        .unwrap();

    let rels = graph.get_relations("/tmp/target_v2.rs").unwrap();
    assert_eq!(rels.len(), 1);
    assert_eq!(rels[0].1, "/tmp/target_v2.rs");
    assert!(graph.get_relations("/tmp/target.rs").unwrap().is_empty());
}

#[test]
fn rename_entity_does_not_create_duplicate() {
    let (graph, _f) = temp_graph();
    graph.upsert(&test_entity("/tmp/orig.rs")).unwrap();
    graph
        .rename_entity("/tmp/orig.rs", "/tmp/moved.rs")
        .unwrap();

    let all = graph.all().unwrap();
    assert_eq!(all.len(), 1, "rename must not create a duplicate entity");
}

#[test]
fn rename_entity_old_not_found_returns_outcome() {
    let (graph, _f) = temp_graph();
    let outcome = graph.rename_entity("/tmp/ghost.rs", "/tmp/new.rs").unwrap();
    assert_eq!(outcome, RenameOutcome::OldNotFound);
}

#[test]
fn rename_entity_over_existing_resolves_conflict() {
    let (graph, _f) = temp_graph();
    let mut old = test_entity("/tmp/old.rs");
    old.summary = Some("old summary".to_string());
    graph.upsert(&old).unwrap();
    // new_path already exists (would be overwritten by OS rename)
    graph.upsert(&test_entity("/tmp/new.rs")).unwrap();
    graph
        .upsert_relation("/tmp/caller.rs", "/tmp/new.rs", "mod")
        .unwrap();

    let outcome = graph.rename_entity("/tmp/old.rs", "/tmp/new.rs").unwrap();
    assert_eq!(outcome, RenameOutcome::ConflictResolved);

    // old path gone, new path has old entity's data
    assert!(graph.get_by_path("/tmp/old.rs").unwrap().is_none());
    let got = graph.get_by_path("/tmp/new.rs").unwrap().unwrap();
    assert_eq!(got.summary.as_deref(), Some("old summary"));

    // relations to the overwritten entity were removed
    assert!(graph.get_relations("/tmp/caller.rs").unwrap().is_empty());
}

#[test]
fn rename_preserves_relation_dedup() {
    // If src already had a relation to new_path before rename, no duplicate is created.
    let (graph, _f) = temp_graph();
    graph.upsert(&test_entity("/tmp/src.rs")).unwrap();
    graph.upsert(&test_entity("/tmp/dep.rs")).unwrap();
    graph.upsert(&test_entity("/tmp/other.rs")).unwrap();
    graph
        .upsert_relation("/tmp/src.rs", "/tmp/dep.rs", "mod")
        .unwrap();
    // also: src already imports other.rs (which is about to be renamed to dep.rs target)
    // Edge: some X already points to the new_path... set up a different scenario:
    // src has both (src→dep) and (src→other); rename other→dep2
    graph
        .upsert_relation("/tmp/src.rs", "/tmp/other.rs", "mod")
        .unwrap();
    graph
        .rename_entity("/tmp/other.rs", "/tmp/dep2.rs")
        .unwrap();

    let rels = graph.get_relations("/tmp/src.rs").unwrap();
    assert_eq!(rels.len(), 2);
}

#[test]
fn get_by_hash_returns_matching_entities() {
    let (graph, _f) = temp_graph();
    let mut e1 = test_entity("/tmp/f1.rs");
    e1.content_hash = Some("deadbeef".to_string());
    let mut e2 = test_entity("/tmp/f2.rs");
    e2.content_hash = Some("deadbeef".to_string());
    let mut e3 = test_entity("/tmp/f3.rs");
    e3.content_hash = Some("cafecafe".to_string());

    graph.upsert(&e1).unwrap();
    graph.upsert(&e2).unwrap();
    graph.upsert(&e3).unwrap();

    let matches = graph.get_by_hash("deadbeef").unwrap();
    assert_eq!(matches.len(), 2);
    let paths: Vec<_> = matches.iter().map(|e| e.path.as_str()).collect();
    assert!(paths.contains(&"/tmp/f1.rs"));
    assert!(paths.contains(&"/tmp/f2.rs"));
}

#[test]
fn find_supports_offset_and_count() {
    let (graph, _f) = temp_graph();

    for i in 0..3 {
        let mut entity = test_entity(&format!("/tmp/file-{i}.rs"));
        entity.modified_at = 100 + i;
        graph.upsert(&entity).unwrap();
    }

    let filter = FindFilter {
        limit: 1,
        offset: 1,
        ..Default::default()
    };
    let page = graph.find(&filter).unwrap();
    let total = graph.count_find(&FindFilter::default()).unwrap();

    assert_eq!(page.len(), 1);
    assert_eq!(total, 3);
}

// ── history tests ─────────────────────────────────────────────────────────────

#[test]
fn history_records_created_on_first_upsert() {
    let (graph, _f) = temp_graph();
    let entity = test_entity("/tmp/history_new.rs");
    graph.upsert(&entity).unwrap();

    let entries = graph.get_history("/tmp/history_new.rs", 10).unwrap();
    assert_eq!(entries.len(), 1, "one 'created' entry expected");
    assert_eq!(entries[0].event, "created");
    assert_eq!(
        entries[0].new_lifecycle.as_deref(),
        Some(entity.lifecycle.as_str())
    );
}

#[test]
fn history_records_lifecycle_transition() {
    let (graph, _f) = temp_graph();
    let mut entity = test_entity("/tmp/lifecycle_test.rs");
    entity.lifecycle = LifecycleState::Active;
    graph.upsert(&entity).unwrap();

    entity.lifecycle = LifecycleState::Dormant;
    graph.upsert(&entity).unwrap();

    let entries = graph.get_history("/tmp/lifecycle_test.rs", 20).unwrap();
    let lifecycle_events: Vec<_> = entries.iter().filter(|e| e.event == "lifecycle").collect();
    assert_eq!(lifecycle_events.len(), 1);
    assert_eq!(lifecycle_events[0].old_lifecycle.as_deref(), Some("active"));
    assert_eq!(
        lifecycle_events[0].new_lifecycle.as_deref(),
        Some("dormant")
    );
}

#[test]
fn history_records_content_change() {
    let (graph, _f) = temp_graph();
    let mut entity = test_entity("/tmp/content_change.rs");
    entity.content_hash = Some("hash-v1".to_string());
    graph.upsert(&entity).unwrap();

    entity.content_hash = Some("hash-v2".to_string());
    graph.upsert(&entity).unwrap();

    let entries = graph.get_history("/tmp/content_change.rs", 20).unwrap();
    let modified: Vec<_> = entries.iter().filter(|e| e.event == "modified").collect();
    assert_eq!(modified.len(), 1);
    assert_eq!(modified[0].content_hash.as_deref(), Some("hash-v2"));
}

#[test]
fn history_records_delete() {
    let (graph, _f) = temp_graph();
    let entity = test_entity("/tmp/delete_me.rs");
    graph.upsert(&entity).unwrap();
    graph.delete_by_path("/tmp/delete_me.rs").unwrap();

    let entries = graph.get_history("/tmp/delete_me.rs", 20).unwrap();
    let deleted: Vec<_> = entries.iter().filter(|e| e.event == "deleted").collect();
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].old_lifecycle.as_deref(), Some("active"));
}

#[test]
fn history_records_rename() {
    let (graph, _f) = temp_graph();
    let entity = test_entity("/tmp/old_name.rs");
    graph.upsert(&entity).unwrap();
    graph
        .rename_entity("/tmp/old_name.rs", "/tmp/new_name.rs")
        .unwrap();

    let entries = graph.get_history("/tmp/new_name.rs", 20).unwrap();
    let renamed: Vec<_> = entries.iter().filter(|e| e.event == "renamed").collect();
    assert_eq!(renamed.len(), 1);
    assert_eq!(renamed[0].old_path.as_deref(), Some("/tmp/old_name.rs"));
}

#[test]
fn history_empty_for_unknown_path() {
    let (graph, _f) = temp_graph();
    let entries = graph.get_history("/no/such/file.rs", 10).unwrap();
    assert!(entries.is_empty());
}

#[test]
fn history_limit_respected() {
    let (graph, db) = temp_graph();
    let mut entity = test_entity("/tmp/many_events.rs");
    entity.content_hash = Some("h0".to_string());
    graph.upsert(&entity).unwrap();
    let connection = rusqlite::Connection::open(db.path()).unwrap();
    for i in 1..=5 {
        connection
            .execute(
                "UPDATE entity_history SET recorded_at = recorded_at - 10 WHERE id = (SELECT MAX(id) FROM entity_history WHERE event = 'modified')",
                [],
            )
            .unwrap();
        entity.content_hash = Some(format!("h{i}"));
        graph.upsert(&entity).unwrap();
    }

    let all = graph.get_history("/tmp/many_events.rs", 100).unwrap();
    let limited = graph.get_history("/tmp/many_events.rs", 3).unwrap();
    assert!(all.len() > 3);
    assert_eq!(limited.len(), 3);
}

fn count(db: &NamedTempFile, sql: &str) -> i64 {
    rusqlite::Connection::open(db.path())
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

#[test]
fn sensitive_file_content_is_never_stored() {
    let (graph, db) = temp_graph();
    let dir = tempfile::tempdir().unwrap();
    let path = std::fs::canonicalize(dir.path()).unwrap().join("prod.env");
    std::fs::write(&path, "API_KEY=one\n").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();
    std::fs::write(&path, "API_KEY=two\n").unwrap();
    graph
        .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
        .unwrap();
    graph
        .update_fts(path.to_str().unwrap(), "prod.env", "API_KEY=two")
        .unwrap();

    assert_eq!(count(&db, "SELECT COUNT(*) FROM file_snapshots"), 0);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM entity_history
             WHERE text_change IS NOT NULL OR before_text IS NOT NULL"
        ),
        0
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM entities_fts"), 0);
    // the file itself stays in the graph, only its content is withheld
    assert!(graph.get_by_path(path.to_str().unwrap()).unwrap().is_some());
}

#[test]
fn purge_removes_content_stored_before_a_path_was_sensitive() {
    let (graph, db) = temp_graph();
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let keep = root.join("notes.txt");
    let leaked = root.join("leaked.txt");
    for path in [&keep, &leaked] {
        std::fs::write(path, "v1\n").unwrap();
        graph
            .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
            .unwrap();
        std::fs::write(path, "v2\n").unwrap();
        graph
            .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
            .unwrap();
        graph.update_fts(path.to_str().unwrap(), "x", "v2").unwrap();
    }
    // Simulate rows written by an older version for a path now sensitive.
    let env_file = root.join("example.env");
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    for table in ["entities", "entity_history", "entities_fts"] {
        conn.execute(
            &format!("UPDATE {table} SET path = ?1 WHERE path = ?2"),
            [env_file.to_str().unwrap(), leaked.to_str().unwrap()],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO entity_history_archive
           (id, entity_id, path, event, recorded_at, text_change)
         VALUES (999, 'x', ?1, 'modified', 1, 'old secret')",
        [env_file.to_str().unwrap()],
    )
    .unwrap();
    let snapshots_before = count(&db, "SELECT COUNT(*) FROM file_snapshots");

    assert!(graph.purge_sensitive_content().unwrap() > 0);
    assert_eq!(graph.purge_sensitive_content().unwrap(), 0, "idempotent");

    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM file_snapshots"),
        snapshots_before - 1
    );
    let leftover = format!(
        "SELECT
           (SELECT COUNT(*) FROM entity_history WHERE path = '{0}'
              AND (text_change IS NOT NULL OR before_text IS NOT NULL))
         + (SELECT COUNT(*) FROM entity_history_archive WHERE path = '{0}' AND text_change IS NOT NULL)
         + (SELECT COUNT(*) FROM entities_fts WHERE path = '{0}')",
        env_file.display()
    );
    assert_eq!(count(&db, &leftover), 0);
    // non-sensitive content is untouched
    let kept = format!(
        "SELECT COUNT(*) FROM entities_fts WHERE path = '{}'",
        keep.display()
    );
    assert_eq!(count(&db, &kept), 1);
    assert!(graph
        .get_history(keep.to_str().unwrap(), 10)
        .unwrap()
        .iter()
        .any(|entry| entry.text_change.is_some()));
}

#[test]
fn purge_follows_entity_renamed_to_sensitive_name() {
    let (graph, db) = temp_graph();
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let notes = root.join("notes.txt");
    std::fs::write(&notes, "token=one\n").unwrap();
    graph
        .upsert(&Entity::from_path(notes.to_str().unwrap()).unwrap())
        .unwrap();
    std::fs::write(&notes, "token=two\n").unwrap();
    graph
        .upsert(&Entity::from_path(notes.to_str().unwrap()).unwrap())
        .unwrap();
    // The file becomes prod.env; older history rows keep the benign path.
    let env_file = root.join("prod.env");
    std::fs::rename(&notes, &env_file).unwrap();
    graph
        .rename_entity(notes.to_str().unwrap(), env_file.to_str().unwrap())
        .unwrap();
    assert!(
        count(
            &db,
            "SELECT COUNT(*) FROM entity_history WHERE text_change IS NOT NULL"
        ) > 0
    );

    graph.purge_sensitive_content().unwrap();

    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM entity_history
             WHERE text_change IS NOT NULL OR before_text IS NOT NULL"
        ),
        0
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM file_snapshots"), 0);
}

#[test]
fn purge_drops_snapshots_of_deleted_entities() {
    let (graph, db) = temp_graph();
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute(
        "INSERT INTO file_snapshots(entity_id, content_hash, content) VALUES ('gone', 'h', 'x')",
        [],
    )
    .unwrap();

    assert_eq!(graph.purge_sensitive_content().unwrap(), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM file_snapshots"), 0);
}

#[test]
fn a_scan_batch_waits_for_another_writer_instead_of_failing() {
    let (graph, db) = temp_graph();
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<_> = (0..3)
        .map(|i| {
            let path = dir.path().join(format!("f{i}.txt"));
            std::fs::write(&path, format!("{i}\n")).unwrap();
            let entity = Entity::from_path(path.to_str().unwrap()).unwrap();
            let text = organon_core::graph::snapshot_text(&entity);
            (entity, text)
        })
        .collect();

    // Another process (the MCP server's freshness refresh) is mid-write and
    // commits while the batch waits.
    let other = rusqlite::Connection::open(db.path()).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    other
        .execute(
            "INSERT INTO entity_history (entity_id, path, event, recorded_at, observation_gap)
             VALUES ('x', '/elsewhere', 'created', 1, 0)",
            [],
        )
        .unwrap();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        other.execute_batch("COMMIT").unwrap();
    });
    let failed = graph.upsert_scanned_batch(&files).unwrap();
    writer.join().unwrap();
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(graph.all().unwrap().len(), 3);
}
