"""Tests for ai/indexer.py — run_once logic."""

import hashlib
import os
import sqlite3
from contextlib import closing
from pathlib import Path
from unittest.mock import patch

import pytest

from ai.embeddings.store import EMBED_DIM, _get_table, get_all_entries
from ai.extractor.extract import FTS_MAX_CHARS
from ai.indexer import (
    LEGACY_FTS_CHARS,
    _readable_file,
    get_entities,
    get_fts_paths,
    health_line,
    prune_fts,
    prune_vectors,
    reconcile_lancedb_paths,
    run_once,
    vector_coverage,
)
from ai.relations.extract import RELATIONS_VERSION
from ai.relations.store import relations_scopes_done

# ── fixtures ──────────────────────────────────────────────────────────────────


@pytest.fixture
def tmp_db(tmp_path):
    """Minimal entities.db with a few rows."""
    db = tmp_path / "entities.db"
    conn = sqlite3.connect(str(db))
    conn.execute("""
        CREATE TABLE entities (
            id TEXT, path TEXT, name TEXT, extension TEXT,
            size_bytes INTEGER, created_at INTEGER, modified_at INTEGER,
            accessed_at INTEGER, lifecycle TEXT, content_hash TEXT, summary TEXT
        )
    """)
    conn.execute("""
        CREATE TABLE relationships (
            from_path TEXT, to_path TEXT, kind TEXT, created_at INTEGER,
            PRIMARY KEY (from_path, to_path, kind)
        )
    """)
    conn.executemany(
        "INSERT INTO entities VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        [
            ("1", "/src/main.py", "main.py", ".py", 100, 0, 0, 0, "active", "hash_main", None),
            ("2", "/src/utils.py", "utils.py", ".py", 200, 0, 0, 0, "active", "hash_utils", None),
            ("3", "/src/dead.py", "dead.py", ".py", 50, 0, 0, 0, "dead", "hash_dead", None),
            ("4", "/src/nohash.py", "nohash.py", ".py", 10, 0, 0, 0, "active", None, None),
        ],
    )
    conn.commit()
    conn.close()
    return db


def test_health_line_reports_indexer_ok():
    health = health_line()
    assert health.startswith("organon-indexer ")
    assert " ok " in health
    assert "python " in health


# ── get_entities ──────────────────────────────────────────────────────────────


def test_get_entities_excludes_dead(tmp_db):
    entities = get_entities(tmp_db)
    paths = [e["path"] for e in entities]
    assert "/src/dead.py" not in paths


def test_get_entities_excludes_no_hash(tmp_db):
    entities = get_entities(tmp_db)
    paths = [e["path"] for e in entities]
    assert "/src/nohash.py" not in paths


def test_get_entities_returns_active(tmp_db):
    entities = get_entities(tmp_db)
    paths = [e["path"] for e in entities]
    assert "/src/main.py" in paths
    assert "/src/utils.py" in paths


def test_get_entities_scopes_to_path_prefix(tmp_db):
    conn = sqlite3.connect(str(tmp_db))
    conn.execute(
        "INSERT INTO entities VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        ("5", "/other/app.py", "app.py", ".py", 100, 0, 0, 0, "active", "hash_other", None),
    )
    conn.commit()
    conn.close()

    entities = get_entities(tmp_db, path_prefixes=["/src"])
    paths = {e["path"] for e in entities}

    assert paths == {"/src/main.py", "/src/utils.py"}


@pytest.fixture(autouse=True)
def no_compaction():
    """Compaction would open the default vector store; tests assert calls instead."""
    with patch("ai.indexer.compact") as compact:
        yield compact


# ── run_once ──────────────────────────────────────────────────────────────────


def test_run_once_indexes_new_files(tmp_db, tmp_path):
    str(tmp_path / "vectors")
    with (
        patch("ai.indexer.extract_text", return_value="some content"),
        patch("ai.indexer.index_files") as mock_index,
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        stats = run_once(tmp_db)

    assert stats["indexed"] == 2  # main.py + utils.py (dead and nohash excluded)
    assert mock_index.call_count == 1  # one batch
    assert [item[0] for item in mock_index.call_args.args[0]] == ["/src/main.py", "/src/utils.py"]


def test_run_once_batches_vectors_and_compacts_once(tmp_db, no_compaction):
    with (
        patch("ai.indexer.VECTOR_BATCH", 1),
        patch("ai.indexer.extract_text", return_value="some content"),
        patch("ai.indexer.index_files") as mock_index,
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        stats = run_once(tmp_db, vectors_db_path="vec")

    assert mock_index.call_count == 2  # batch size 1
    assert stats["indexed"] == 2
    no_compaction.assert_called_once_with("vec")


def test_run_once_without_writes_does_not_compact(tmp_db, no_compaction):
    with (
        patch("ai.indexer.extract_text", return_value=None),
        patch("ai.indexer.get_all_entries", return_value=[]),
    ):
        run_once(tmp_db)

    no_compaction.assert_not_called()


def test_run_once_refreshes_route_index_even_without_vector_changes(tmp_db):
    with (
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_text", return_value=None),
        patch("ai.indexer.discover_routes", return_value=[]) as discover,
        patch("ai.indexer.replace_route_index") as replace,
    ):
        run_once(tmp_db, path_prefixes=["/src"])

    discover.assert_called_once()
    replace.assert_called_once_with(tmp_db, [], ["/src"])


def test_run_once_skips_already_indexed(tmp_db):
    with (
        patch("ai.indexer.extract_text", return_value="content"),
        patch("ai.indexer.index_files") as mock_index,
        patch(
            "ai.indexer.get_all_entries",
            return_value=[{"path": "/src/main.py", "content_hash": "hash_main"}],
        ),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        stats = run_once(tmp_db)

    # only utils.py should be indexed (main.py skipped)
    indexed_paths = [item[0] for c in mock_index.call_args_list for item in c.args[0]]
    assert "/src/main.py" not in indexed_paths
    assert "/src/utils.py" in indexed_paths
    assert stats["indexed"] == 1


def test_run_once_skips_no_text(tmp_db):
    with (
        patch("ai.indexer.extract_text", return_value=None),
        patch("ai.indexer.index_files") as mock_index,
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        stats = run_once(tmp_db)

    assert stats["indexed"] == 0
    assert mock_index.call_count == 0
    assert stats["skipped"] == 2


def test_run_once_skips_empty_text(tmp_db):
    with (
        patch("ai.indexer.extract_text", return_value="   \n  "),
        patch("ai.indexer.index_files") as mock_index,
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        run_once(tmp_db)

    assert mock_index.call_count == 0


def test_run_once_counts_errors(tmp_db):
    with (
        patch("ai.indexer.extract_text", return_value="content"),
        patch("ai.indexer.index_files", side_effect=RuntimeError("embed failed")),
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        stats = run_once(tmp_db)

    assert stats["errors"] == 2
    assert stats["indexed"] == 0


def test_run_once_extracts_relations(tmp_db):
    fake_rels = [("/src/main.py", "/src/utils.py", "imports")]
    with (
        patch("ai.indexer.extract_text", return_value="content"),
        patch("ai.indexer.index_files"),
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_relations", return_value=fake_rels),
        patch("ai.indexer.upsert_relations") as mock_upsert,
    ):
        run_once(tmp_db)

    assert mock_upsert.called
    # relations should be stored with the db_path
    call_args = mock_upsert.call_args
    assert call_args.kwargs["db_path"] == tmp_db


def test_run_once_replaces_stale_outgoing_relations(tmp_db):
    with (
        patch("ai.indexer.extract_text", return_value="content"),
        patch("ai.indexer.index_files"),
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch(
            "ai.indexer.extract_relations",
            return_value=[("/src/main.py", "/src/utils.py", "imports")],
        ),
    ):
        run_once(tmp_db)

    conn = sqlite3.connect(str(tmp_db))
    conn.execute(
        "UPDATE entities SET content_hash = ? WHERE path = ?",
        ("hash_main_v2", "/src/main.py"),
    )
    conn.commit()
    conn.close()

    with (
        patch("ai.indexer.extract_text", return_value="content changed"),
        patch("ai.indexer.index_files"),
        patch(
            "ai.indexer.get_all_entries",
            return_value=[
                {"path": "/src/main.py", "content_hash": "hash_main"},
                {"path": "/src/utils.py", "content_hash": "hash_utils"},
            ],
        ),
        patch(
            "ai.indexer.extract_relations",
            return_value=[("/src/main.py", "/src/other.py", "imports")],
        ),
    ):
        run_once(tmp_db)

    conn = sqlite3.connect(str(tmp_db))
    rows = conn.execute(
        "SELECT from_path, to_path, kind FROM relationships ORDER BY from_path, to_path"
    ).fetchall()
    conn.close()
    assert rows == [("/src/main.py", "/src/other.py", "imports")]


def test_run_once_backfills_relations_of_unchanged_files_once(tmp_db):
    indexed = [
        {"path": "/src/main.py", "content_hash": "hash_main"},
        {"path": "/src/utils.py", "content_hash": "hash_utils"},
    ]
    fts = {"/src/main.py", "/src/utils.py"}
    with (
        patch("ai.indexer.get_all_entries", return_value=indexed),
        patch("ai.indexer.get_fts_paths", return_value=fts),
        patch("ai.indexer.extract_text") as mock_text,
        patch("ai.indexer.extract_relations", return_value=[]) as mock_rels,
    ):
        run_once(tmp_db)
        assert mock_text.call_count == 0  # nothing re-indexed ...
        assert {c.args[0] for c in mock_rels.call_args_list} == {"/src/main.py", "/src/utils.py"}

        mock_rels.reset_mock()
        run_once(tmp_db)
        assert mock_rels.call_count == 0  # ... and the backfill runs once


def test_scoped_runs_backfill_each_scope_once(tmp_db):
    entries = [{"path": "/src/main.py", "content_hash": "hash_main"}]
    with (
        patch("ai.indexer.get_all_entries", return_value=entries),
        patch("ai.indexer.get_fts_paths", return_value={"/src/main.py"}),
        patch("ai.indexer.extract_relations", return_value=[]) as mock_rels,
    ):
        # The watch indexer always runs scoped to its roots.
        run_once(tmp_db, path_prefixes=["/src"])
        assert {c.args[0] for c in mock_rels.call_args_list} == {"/src/main.py", "/src/utils.py"}
        mock_rels.reset_mock()
        run_once(tmp_db, path_prefixes=["/src"])
        assert mock_rels.call_count == 0
        # A narrower scope is covered; a full run still backfills the rest.
        run_once(tmp_db, path_prefixes=["/src/main.py"])
        assert mock_rels.call_count == 0
    assert relations_scopes_done(RELATIONS_VERSION, db_path=tmp_db) == ["/src"]


def test_run_once_returns_all_stat_keys(tmp_db):
    with (
        patch("ai.indexer.extract_text", return_value="x"),
        patch("ai.indexer.index_files"),
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        stats = run_once(tmp_db)

    assert {"total", "indexed", "skipped", "errors", "sensitive_skipped"} == set(stats.keys())


def test_prune_vectors_removes_deleted_and_sensitive_entries(tmp_path):
    entries = [
        {"path": "/src/live.py", "content_hash": "live"},
        {"path": "/src/deleted.py", "content_hash": "deleted"},
        {"path": "/src/.env", "content_hash": "secret"},
        {"path": "/other/outside.py", "content_hash": "outside"},
    ]
    with patch("ai.indexer.delete_path_from_store", return_value=True) as delete:
        removed = prune_vectors(
            entries,
            {"/src/live.py", "/src/.env"},
            vectors_db_path=str(tmp_path / "vectors"),
            path_prefixes=["/src"],
        )

    assert removed == 2
    assert [call.args[0] for call in delete.call_args_list] == ["/src/deleted.py", "/src/.env"]


def test_prune_fts_removes_deleted_and_sensitive_entries(tmp_db):
    conn = sqlite3.connect(str(tmp_db))
    conn.execute("CREATE VIRTUAL TABLE entities_fts USING fts5(path UNINDEXED, name, content)")
    conn.executemany(
        "INSERT INTO entities_fts(path, name, content) VALUES (?, ?, ?)",
        [
            ("/src/main.py", "main.py", "live"),
            ("/src/deleted.py", "deleted.py", "stale"),
            ("/src/.env", ".env", "secret"),
        ],
    )
    conn.commit()
    conn.close()

    assert prune_fts(tmp_db, {"/src/main.py"}, ["/src"]) == 2

    conn = sqlite3.connect(str(tmp_db))
    paths = conn.execute("SELECT path FROM entities_fts ORDER BY path").fetchall()
    conn.close()
    assert paths == [("/src/main.py",)]


def _seed_vectors(path, rows):
    table = _get_table(str(path))
    table.add(
        [
            {
                "path": row_path,
                "content_hash": content_hash,
                "text_preview": "fixture",
                "vector": [0.0] * EMBED_DIM,
                "indexed_at": 0,
            }
            for row_path, content_hash in rows
        ]
    )


def _seed_fts(db, rows):
    conn = sqlite3.connect(str(db))
    conn.execute(
        "CREATE VIRTUAL TABLE IF NOT EXISTS entities_fts USING fts5(path UNINDEXED, name, content)"
    )
    conn.executemany(
        "INSERT INTO entities_fts(path, name, content) VALUES (?, ?, ?)",
        [(path, Path(path).name, "fixture") for path in rows],
    )
    conn.commit()
    conn.close()


def test_run_once_prunes_stale_sensitive_and_scoped_vectors(tmp_db, tmp_path):
    conn = sqlite3.connect(str(tmp_db))
    conn.execute(
        "INSERT INTO entities VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        ("5", "/src/.env", ".env", "", 10, 0, 0, 0, "active", "hash_env", None),
    )
    conn.execute(
        "INSERT INTO entities VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        (
            "6",
            "/other/outside.py",
            "outside.py",
            ".py",
            10,
            0,
            0,
            0,
            "active",
            "hash_outside",
            None,
        ),
    )
    conn.commit()
    conn.close()

    vectors = tmp_path / "vectors"
    _seed_vectors(
        vectors,
        [
            ("/src/main.py", "hash_main"),
            ("/src/dead.py", "hash_dead"),
            ("/src/.env", "hash_env"),
            ("/other/outside.py", "hash_outside"),
        ],
    )
    _seed_fts(tmp_db, ["/src/main.py", "/src/dead.py", "/src/.env"])

    with (
        patch("ai.indexer.extract_text", return_value="content"),
        patch("ai.indexer.index_files"),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        run_once(tmp_db, vectors_db_path=str(vectors), path_prefixes=["/src"])

    vector_paths = {entry["path"] for entry in get_all_entries(db_path=str(vectors))}
    assert vector_paths == {"/src/main.py", "/other/outside.py"}

    conn = sqlite3.connect(str(tmp_db))
    fts_paths = {row[0] for row in conn.execute("SELECT path FROM entities_fts")}
    conn.close()
    assert fts_paths == {"/src/main.py", "/src/utils.py"}


def test_prune_vectors_removes_active_lockfile_vectors(tmp_path):
    entries = [
        {"path": "/src/live.py", "content_hash": "live"},
        {"path": "/src/uv.lock", "content_hash": "lock"},
    ]
    with patch("ai.indexer.delete_path_from_store", return_value=True) as delete:
        removed = prune_vectors(
            entries, {"/src/live.py", "/src/uv.lock"}, vectors_db_path=str(tmp_path / "v")
        )

    assert removed == 1
    assert [call.args[0] for call in delete.call_args_list] == ["/src/uv.lock"]


def test_run_once_keeps_lockfiles_in_fts_only(tmp_db, tmp_path):
    conn = sqlite3.connect(str(tmp_db))
    conn.execute(
        "INSERT INTO entities VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        ("7", "/src/Cargo.lock", "Cargo.lock", ".lock", 10, 0, 0, 0, "active", "hash_lock", None),
    )
    conn.commit()
    conn.close()
    vectors = tmp_path / "vectors"
    # Embedded by an indexer from before lockfiles were excluded.
    _seed_vectors(vectors, [("/src/Cargo.lock", "hash_lock")])

    with (
        patch("ai.indexer.extract_text", return_value="name = 'serde'"),
        patch("ai.indexer.file_hash", side_effect=lambda p: None),
        patch("ai.indexer.index_files") as index_files,
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        run_once(tmp_db, vectors_db_path=str(vectors))

    embedded = {item[0] for call in index_files.call_args_list for item in call.args[0]}
    assert "/src/Cargo.lock" not in embedded
    assert "/src/main.py" in embedded
    assert "/src/Cargo.lock" not in {e["path"] for e in get_all_entries(db_path=str(vectors))}
    conn = sqlite3.connect(str(tmp_db))
    fts_paths = {row[0] for row in conn.execute("SELECT path FROM entities_fts")}
    conn.close()
    assert "/src/Cargo.lock" in fts_paths


def test_run_once_reconciles_renamed_vector_integration(tmp_db, tmp_path):
    conn = sqlite3.connect(str(tmp_db))
    conn.execute(
        "UPDATE entities SET path = ?, name = ? WHERE path = ?",
        ("/src/renamed.py", "renamed.py", "/src/main.py"),
    )
    conn.commit()
    conn.close()

    vectors = tmp_path / "vectors"
    _seed_vectors(vectors, [("/src/main.py", "hash_main")])

    with (
        patch("ai.indexer.extract_text", return_value="content"),
        patch("ai.indexer.index_files"),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        run_once(tmp_db, vectors_db_path=str(vectors), path_prefixes=["/src"])

    vector_paths = {entry["path"] for entry in get_all_entries(db_path=str(vectors))}
    assert vector_paths == {"/src/renamed.py"}


def test_run_once_updates_fts(tmp_db):
    with (
        patch("ai.indexer.extract_text", return_value="Rust graph and SQLite index"),
        patch("ai.indexer.index_files"),
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        run_once(tmp_db)

    conn = sqlite3.connect(str(tmp_db))
    rows = conn.execute("SELECT path FROM entities_fts ORDER BY path").fetchall()
    conn.close()
    assert [r[0] for r in rows] == ["/src/main.py", "/src/utils.py"]


def test_run_once_backfills_fts_when_vectors_already_exist(tmp_db):
    with (
        patch("ai.indexer.extract_text", return_value="content"),
        patch("ai.indexer.index_files") as mock_index,
        patch(
            "ai.indexer.get_all_entries",
            return_value=[
                {"path": "/src/main.py", "content_hash": "hash_main"},
                {"path": "/src/utils.py", "content_hash": "hash_utils"},
            ],
        ),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        stats = run_once(tmp_db)

    conn = sqlite3.connect(str(tmp_db))
    count = conn.execute("SELECT COUNT(*) FROM entities_fts").fetchone()[0]
    conn.close()
    assert count == 2
    assert mock_index.call_count == 0
    assert stats["indexed"] == 0


def test_run_once_indexes_and_embeds_the_long_text(tmp_db):
    """The store embeds the text in chunks, so the indexer passes all of it."""
    long_text = "head " + "filler " * 10_000 + "deep_identifier_at_the_end"
    with (
        patch("ai.indexer.extract_text", return_value=long_text) as mock_extract,
        patch("ai.indexer.index_files") as mock_index,
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        run_once(tmp_db)

    assert mock_extract.call_args.kwargs == {"max_chars": FTS_MAX_CHARS}
    embedded = mock_index.call_args.args[0][0][1]
    assert embedded == long_text
    conn = sqlite3.connect(str(tmp_db))
    found = conn.execute(
        "SELECT path FROM entities_fts WHERE entities_fts MATCH 'deep_identifier_at_the_end'"
    ).fetchall()
    conn.close()
    assert found, "text past the first 4000 characters must be searchable"


def test_rows_cut_by_older_versions_are_extracted_again(tmp_db):
    _seed_fts(tmp_db, [])
    conn = sqlite3.connect(str(tmp_db))
    conn.executemany(
        "INSERT INTO entities_fts(path, name, content) VALUES (?, ?, ?)",
        [("/src/main.py", "main.py", "x" * LEGACY_FTS_CHARS), ("/src/utils.py", "utils.py", "y")],
    )
    conn.commit()
    conn.close()
    assert get_fts_paths(tmp_db) == {"/src/utils.py"}

    with (
        patch("ai.indexer.extract_text", return_value="the full text, longer than before"),
        patch("ai.indexer.index_files") as mock_index,
        patch(
            "ai.indexer.get_all_entries",
            return_value=[
                {"path": "/src/main.py", "content_hash": "hash_main"},
                {"path": "/src/utils.py", "content_hash": "hash_utils"},
            ],
        ),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        run_once(tmp_db)

    assert mock_index.call_count == 0, "no re-embedding"
    conn = sqlite3.connect(str(tmp_db))
    content = conn.execute(
        "SELECT content FROM entities_fts WHERE path = '/src/main.py'"
    ).fetchone()[0]
    conn.close()
    assert content == "the full text, longer than before"
    assert get_fts_paths(tmp_db) == {"/src/main.py", "/src/utils.py"}


def test_run_once_scopes_to_path_prefix(tmp_db):
    conn = sqlite3.connect(str(tmp_db))
    conn.execute(
        "INSERT INTO entities VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        ("5", "/other/app.py", "app.py", ".py", 100, 0, 0, 0, "active", "hash_other", None),
    )
    conn.commit()
    conn.close()

    with (
        patch("ai.indexer.extract_text", return_value="content"),
        patch("ai.indexer.index_files") as mock_index,
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        stats = run_once(tmp_db, path_prefixes=["/src"])

    indexed_paths = {item[0] for call in mock_index.call_args_list for item in call.args[0]}
    assert indexed_paths == {"/src/main.py", "/src/utils.py"}
    assert stats["total"] == 2


# ── reconcile_lancedb_paths ───────────────────────────────────────────────────


def test_reconcile_updates_stale_path(tmp_db):
    """Lancedb entry whose path no longer exists in SQLite but hash matches a
    new SQLite path should have its path updated."""
    # main.py was renamed to main_v2.py in SQLite (simulate by changing DB)
    conn = sqlite3.connect(str(tmp_db))
    conn.execute(
        "UPDATE entities SET path = ?, name = ? WHERE path = ?",
        ("/src/main_v2.py", "main_v2.py", "/src/main.py"),
    )
    conn.commit()
    conn.close()

    # lancedb still has the old path
    stale_entries = [{"path": "/src/main.py", "content_hash": "hash_main"}]

    with (
        patch("ai.indexer.get_all_entries", return_value=stale_entries),
        patch("ai.indexer.update_path_in_store", return_value=True) as mock_update,
    ):
        count = reconcile_lancedb_paths(tmp_db)

    assert count == 1
    mock_update.assert_called_once_with("/src/main.py", "/src/main_v2.py", db_path=None)


def test_reconcile_skips_valid_paths(tmp_db):
    """Lancedb entries whose path is still present in SQLite are not touched."""
    ldb_entries = [
        {"path": "/src/main.py", "content_hash": "hash_main"},
        {"path": "/src/utils.py", "content_hash": "hash_utils"},
    ]
    with (
        patch("ai.indexer.get_all_entries", return_value=ldb_entries),
        patch("ai.indexer.update_path_in_store") as mock_update,
    ):
        count = reconcile_lancedb_paths(tmp_db)

    assert count == 0
    mock_update.assert_not_called()


def test_reconcile_skips_ambiguous_hash(tmp_db):
    """If multiple SQLite entities share the same hash as a stale lancedb entry,
    the entry is NOT updated (ambiguous)."""
    # Give main.py and utils.py the same hash
    conn = sqlite3.connect(str(tmp_db))
    conn.execute("UPDATE entities SET content_hash = ? WHERE path = ?", ("same", "/src/utils.py"))
    conn.execute("UPDATE entities SET content_hash = ? WHERE path = ?", ("same", "/src/main.py"))
    conn.commit()
    conn.close()

    ldb_entries = [{"path": "/src/old.py", "content_hash": "same"}]
    with (
        patch("ai.indexer.get_all_entries", return_value=ldb_entries),
        patch("ai.indexer.update_path_in_store") as mock_update,
    ):
        count = reconcile_lancedb_paths(tmp_db)

    assert count == 0
    mock_update.assert_not_called()


def test_reconcile_skips_when_no_sqlite_match(tmp_db):
    """Stale lancedb path with no hash match in SQLite → not updated (orphan)."""
    ldb_entries = [{"path": "/old/orphan.py", "content_hash": "unknown_hash"}]
    with (
        patch("ai.indexer.get_all_entries", return_value=ldb_entries),
        patch("ai.indexer.update_path_in_store") as mock_update,
    ):
        count = reconcile_lancedb_paths(tmp_db)

    assert count == 0
    mock_update.assert_not_called()


def test_reconcile_scopes_lancedb_entries(tmp_db):
    conn = sqlite3.connect(str(tmp_db))
    conn.execute(
        "INSERT INTO entities VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        ("5", "/other/main_v2.py", "main_v2.py", ".py", 100, 0, 0, 0, "active", "hash_main", None),
    )
    conn.commit()
    conn.close()

    ldb_entries = [{"path": "/old/main.py", "content_hash": "hash_main"}]
    with (
        patch("ai.indexer.get_all_entries", return_value=ldb_entries),
        patch("ai.indexer.update_path_in_store") as mock_update,
    ):
        count = reconcile_lancedb_paths(tmp_db, path_prefixes=["/src"])

    assert count == 0
    mock_update.assert_not_called()


def test_reconcile_is_nonfatal_on_error(tmp_db):
    """If reconciliation fails for a single entry, the rest still proceed."""
    conn = sqlite3.connect(str(tmp_db))
    conn.execute("UPDATE entities SET path = ? WHERE path = ?", ("/src/a_v2.py", "/src/main.py"))
    conn.execute("UPDATE entities SET path = ? WHERE path = ?", ("/src/b_v2.py", "/src/utils.py"))
    conn.commit()
    conn.close()

    ldb_entries = [
        {"path": "/src/main.py", "content_hash": "hash_main"},
        {"path": "/src/utils.py", "content_hash": "hash_utils"},
    ]

    results = iter([False, True])
    with (
        patch("ai.indexer.get_all_entries", return_value=ldb_entries),
        patch("ai.indexer.update_path_in_store", side_effect=results),
    ):
        count = reconcile_lancedb_paths(tmp_db)

    # Only 1 succeeded (False=fail, True=success)
    assert count == 1


def test_run_once_empty_db(tmp_path, monkeypatch):
    monkeypatch.setenv("ORGANON_VECTORS_DB", str(tmp_path / "vectors"))
    db = tmp_path / "empty.db"
    conn = sqlite3.connect(str(db))
    conn.execute("""
        CREATE TABLE entities (
            id TEXT, path TEXT, name TEXT, extension TEXT,
            size_bytes INTEGER, created_at INTEGER, modified_at INTEGER,
            accessed_at INTEGER, lifecycle TEXT, content_hash TEXT, summary TEXT
        )
    """)
    conn.commit()
    conn.close()

    stats = run_once(db)
    assert stats["total"] == 0
    assert stats["indexed"] == 0


def test_delete_fts_removes_only_that_path(tmp_db):
    from ai.indexer import delete_fts

    _seed_fts(tmp_db, ["/src/main.py", "/src/utils.py"])
    delete_fts(tmp_db, "/src/main.py")

    conn = sqlite3.connect(str(tmp_db))
    paths = [r[0] for r in conn.execute("SELECT path FROM entities_fts")]
    conn.close()
    assert paths == ["/src/utils.py"]


def _disk_entity_db(tmp_path, path, graph_hash):
    db = tmp_path / "disk.db"
    conn = sqlite3.connect(str(db))
    conn.execute(
        "CREATE TABLE entities (id TEXT, path TEXT, name TEXT, extension TEXT, size_bytes INTEGER, "
        "created_at INTEGER, modified_at INTEGER, accessed_at INTEGER, lifecycle TEXT, "
        "content_hash TEXT, summary TEXT)"
    )
    conn.execute(
        "CREATE TABLE relationships (from_path TEXT, to_path TEXT, kind TEXT, created_at INTEGER)"
    )
    conn.execute(
        "INSERT INTO entities VALUES ('1', ?, 'a.py', '.py', 3, 0, 0, 0, 'active', ?, NULL)",
        (str(path), graph_hash),
    )
    conn.commit()
    conn.close()
    return db


def test_run_once_stores_disk_hash_when_graph_is_behind(tmp_path):
    import hashlib

    f = tmp_path / "a.py"
    f.write_bytes(b"new")
    db = _disk_entity_db(tmp_path, f, "old")
    with (
        patch("ai.indexer.index_files") as mock_index,
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
        patch("ai.indexer._index_routes"),
    ):
        run_once(db)

    [(_path, _text, stored_hash)] = mock_index.call_args.args[0]
    assert stored_hash == hashlib.sha256(b"new").hexdigest()


def test_run_once_skips_when_disk_hash_already_indexed(tmp_path):
    import hashlib

    f = tmp_path / "a.py"
    f.write_bytes(b"new")
    db = _disk_entity_db(tmp_path, f, "old")
    indexed = [{"path": str(f), "content_hash": hashlib.sha256(b"new").hexdigest()}]
    with (
        patch("ai.indexer.index_files") as mock_index,
        patch("ai.indexer.get_all_entries", return_value=indexed),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
        patch("ai.indexer._index_routes"),
    ):
        run_once(db)

    assert mock_index.call_count == 0


def test_run_once_marks_no_text_files_and_skips_them_next_time(tmp_path):
    # C1: the periodic indexer records files without text for the search refresh.
    f = tmp_path / "__init__.py"
    f.write_bytes(b"")
    db = _disk_entity_db(tmp_path, f, hashlib.sha256(b"").hexdigest())
    reads = []
    with (
        patch("ai.indexer.extract_text", side_effect=lambda p, **_: reads.append(p) or ""),
        patch("ai.indexer.index_files"),
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer._index_routes"),
    ):
        run_once(db)
        run_once(db)

    conn = sqlite3.connect(str(db))
    marked = conn.execute("SELECT path, content_hash FROM ai_no_text").fetchall()
    conn.close()
    assert marked == [(str(f), hashlib.sha256(b"").hexdigest())]
    assert reads == [str(f)]


def test_run_once_does_not_hash_files_already_indexed(tmp_path):
    # I3: an indexed, unchanged file costs no read.
    f = tmp_path / "a.py"
    f.write_bytes(b"same")
    h = hashlib.sha256(b"same").hexdigest()
    db = _disk_entity_db(tmp_path, f, h)
    hashed = []
    with (
        patch("ai.indexer.file_hash", side_effect=lambda p: hashed.append(p) or h),
        patch("ai.indexer.index_files"),
        patch("ai.indexer.get_all_entries", return_value=[{"path": str(f), "content_hash": h}]),
        patch("ai.indexer._index_routes"),
    ):
        _seed_fts(db, [str(f)])
        run_once(db)

    assert hashed == []


# ── vector coverage / no-text cache ───────────────────────────────────────────


def test_vector_coverage_counts_files_without_text_as_not_embeddable(tmp_db):
    with (
        patch(
            "ai.indexer.get_all_entries",
            return_value=[{"path": "/src/main.py", "content_hash": "hash_main"}],
        ),
        patch("ai.indexer.extract_text", return_value=None) as mock_extract,
    ):
        cov = vector_coverage(tmp_db)

    assert cov == {"vectors": 1, "pending": 0, "not_embeddable": 1}
    # only the file without a vector is read
    assert [c.args[0] for c in mock_extract.call_args_list] == ["/src/utils.py"]


def test_vector_coverage_reports_text_files_without_vectors_as_pending(tmp_db):
    with (
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_text", return_value="def f(): pass"),
    ):
        cov = vector_coverage(tmp_db)

    assert cov == {"vectors": 0, "pending": 2, "not_embeddable": 0}


def test_vector_coverage_treats_stale_hash_as_pending(tmp_db):
    with (
        patch(
            "ai.indexer.get_all_entries",
            return_value=[
                {"path": "/src/main.py", "content_hash": "old_hash"},
                {"path": "/src/utils.py", "content_hash": "hash_utils"},
            ],
        ),
        patch("ai.indexer.extract_text", return_value="x = 1"),
    ):
        cov = vector_coverage(tmp_db)

    assert cov == {"vectors": 2, "pending": 1, "not_embeddable": 0}


def test_vector_coverage_does_not_read_sensitive_files(tmp_db):
    with (
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.is_embeddable", side_effect=lambda p: p != "/src/utils.py"),
        patch("ai.indexer.extract_text", return_value="x = 1") as mock_extract,
    ):
        cov = vector_coverage(tmp_db)

    assert cov == {"vectors": 0, "pending": 1, "not_embeddable": 1}
    assert "/src/utils.py" not in [c.args[0] for c in mock_extract.call_args_list]


def test_vector_coverage_counts_lockfiles_as_not_embeddable(tmp_db):
    conn = sqlite3.connect(str(tmp_db))
    conn.execute(
        "INSERT INTO entities VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        ("8", "/src/uv.lock", "uv.lock", ".lock", 10, 0, 0, 0, "active", "hash_lock", None),
    )
    conn.commit()
    conn.close()
    with (
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_text", return_value="x = 1") as mock_extract,
    ):
        cov = vector_coverage(tmp_db)

    assert cov == {"vectors": 0, "pending": 2, "not_embeddable": 1}
    assert "/src/uv.lock" not in [c.args[0] for c in mock_extract.call_args_list]


def test_vector_coverage_scopes_to_path_prefix(tmp_db):
    with (
        patch(
            "ai.indexer.get_all_entries",
            return_value=[
                {"path": "/src/main.py", "content_hash": "hash_main"},
                {"path": "/other/x.py", "content_hash": "h"},
            ],
        ),
        patch("ai.indexer.extract_text", return_value="x = 1"),
    ):
        cov = vector_coverage(tmp_db, ["/src"])

    assert cov == {"vectors": 1, "pending": 1, "not_embeddable": 0}


def _run_with_cache(tmp_db, cache, readable=True):
    with (
        patch("ai.indexer._readable_file", return_value=readable),
        patch("ai.indexer.extract_text", return_value=None) as mock_extract,
        patch("ai.indexer.index_files"),
        patch("ai.indexer.get_all_entries", return_value=[]),
        patch("ai.indexer.extract_relations", return_value=[]),
        patch("ai.indexer.upsert_relations"),
    ):
        stats = run_once(tmp_db, no_text_cache=cache)
    return stats, mock_extract.call_count


def test_run_once_reads_files_without_text_once_per_content_version(tmp_db):
    cache: set = set()
    first, first_reads = _run_with_cache(tmp_db, cache)
    second, second_reads = _run_with_cache(tmp_db, cache)

    assert first_reads == 2
    assert second_reads == 0
    assert first["skipped"] == second["skipped"] == 2


def test_run_once_rereads_file_when_content_hash_changes(tmp_db):
    cache: set = set()
    _run_with_cache(tmp_db, cache)
    with closing(sqlite3.connect(str(tmp_db))) as conn:
        conn.execute(
            "UPDATE entities SET content_hash = 'hash_main_v2' WHERE path = '/src/main.py'"
        )
        conn.commit()

    _, reads = _run_with_cache(tmp_db, cache)

    assert reads == 1


def test_run_once_without_cache_still_skips_via_ai_no_text_mark(tmp_db):
    # One-shot runs have no in-memory cache; the persistent ai_no_text mark
    # keeps files without text from being re-read on every run.
    _, first_reads = _run_with_cache(tmp_db, None)
    _, second_reads = _run_with_cache(tmp_db, None)

    assert first_reads == 2
    assert second_reads == 0


def test_run_once_drops_cache_entries_for_old_content(tmp_db):
    cache: set = {("/src/main.py", "old_hash"), ("/gone.py", "h")}
    _run_with_cache(tmp_db, cache)

    assert cache == {("/src/main.py", "hash_main"), ("/src/utils.py", "hash_utils")}


def test_run_once_does_not_cache_unreadable_files(tmp_db):
    cache: set = set()
    _run_with_cache(tmp_db, cache, readable=False)
    _, reads = _run_with_cache(tmp_db, cache, readable=False)

    assert cache == set()
    assert reads == 2


def test_readable_file_accepts_empty_and_binary_files(tmp_path):
    empty = tmp_path / "__init__.py"
    empty.write_text("")
    binary = tmp_path / "logo.png"
    binary.write_bytes(b"\x89PNG\x00\x01")

    assert _readable_file(str(empty))
    assert _readable_file(str(binary))


def test_readable_file_rejects_missing_unreadable_and_directories(tmp_path):
    locked = tmp_path / "locked.py"
    locked.write_text("x = 1")
    locked.chmod(0)
    try:
        if os.access(locked, os.R_OK):
            pytest.skip("running as a user that ignores file permissions")
        assert not _readable_file(str(locked))
    finally:
        locked.chmod(0o644)
    assert not _readable_file(str(tmp_path / "missing.py"))
    assert not _readable_file(str(tmp_path))
