"""
Organon indexer daemon.

Reads entity graph from SQLite (maintained by organon-core),
extracts text, embeds, and stores vectors in lancedb.

Usage:
    uv run python -m ai.indexer               # run once
    uv run python -m ai.indexer --watch 30    # run every 30s
    uv run python -m ai.indexer --health
"""

import argparse
import importlib.metadata
import json
import logging
import os
import sqlite3
import sys
import time
from contextlib import closing
from pathlib import Path

from ai.common.ignore import is_ignored
from ai.common.paths import default_db
from ai.common.sensitive import is_sensitive, sensitive_reason
from ai.embeddings.store import (
    compact,
    delete_path_from_store,
    get_all_entries,
    index_files,
    is_embeddable,
    update_path_in_store,
)
from ai.extractor.extract import FTS_MAX_CHARS, MAX_CHARS, extract_text
from ai.freshness import file_hash, mark_no_text, no_text_map
from ai.relations.extract import RELATIONS_VERSION, extract_relations
from ai.relations.store import (
    delete_relations_from,
    mark_relations_done,
    relations_scopes_done,
    upsert_relations,
)
from ai.routes.fastapi import discover_routes, replace_route_index

logger = logging.getLogger(__name__)

PACKAGE_NAME = "organon-ai"
# Files embedded per model call and table write.
VECTOR_BATCH = 16


def indexer_version() -> str:
    try:
        return importlib.metadata.version(PACKAGE_NAME)
    except importlib.metadata.PackageNotFoundError:
        return "0.0.0+local"


def health_line() -> str:
    return f"organon-indexer {indexer_version()} ok (python {sys.version.split()[0]})"


def _normalize_prefixes(path_prefixes: list[str] | None) -> list[str]:
    return [str(Path(prefix).expanduser().resolve()) for prefix in path_prefixes or []]


def _path_in_scope(path: str, path_prefixes: list[str]) -> bool:
    if not path_prefixes:
        return True
    return any(path == prefix or path.startswith(f"{prefix}/") for prefix in path_prefixes)


def _scoped_where(path_prefixes: list[str]) -> tuple[str, list[str]]:
    if not path_prefixes:
        return "", []
    clauses = []
    params = []
    for prefix in path_prefixes:
        clauses.append("(path = ? OR path LIKE ?)")
        params.extend([prefix, f"{prefix}/%"])
    return f" AND ({' OR '.join(clauses)})", params


def get_entities(db_path: Path, path_prefixes: list[str] | None = None) -> list[dict]:
    """Fetch all non-dead entities with a content_hash from SQLite."""
    prefixes = _normalize_prefixes(path_prefixes)
    scoped_where, scoped_params = _scoped_where(prefixes)
    conn = sqlite3.connect(str(db_path))
    conn.row_factory = sqlite3.Row
    try:
        rows = conn.execute(
            "SELECT path, name, content_hash, lifecycle FROM entities "
            "WHERE content_hash IS NOT NULL AND lifecycle != 'dead'"
            f"{scoped_where}",
            scoped_params,
        ).fetchall()
        return [dict(r) for r in rows]
    finally:
        conn.close()


# Older versions stored only this many characters per file. A row of exactly
# this length was most likely cut, so it is re-extracted once (no re-embedding).
# A file whose text really is this long is re-read on every run; that is cheap.
LEGACY_FTS_CHARS = 4000


def get_fts_paths(db_path: Path, path_prefixes: list[str] | None = None) -> set[str]:
    """Paths with a complete FTS row (rows cut by older versions excluded)."""
    prefixes = _normalize_prefixes(path_prefixes)
    scoped_where, scoped_params = _scoped_where(prefixes)
    # `closing` guarantees the connection is closed; the inner `conn` context
    # manager handles commit/rollback. sqlite3's own CM never closes.
    with closing(sqlite3.connect(str(db_path))) as conn, conn:
        conn.row_factory = sqlite3.Row
        conn.execute(
            "CREATE VIRTUAL TABLE IF NOT EXISTS entities_fts USING fts5("
            "path UNINDEXED, name, content)"
        )
        rows = conn.execute(
            f"SELECT path FROM entities_fts WHERE length(content) != ?{scoped_where}",
            [LEGACY_FTS_CHARS, *scoped_params],
        ).fetchall()
    return {r["path"] for r in rows}


def update_fts(db_path: Path, path: str, name: str, text: str) -> None:
    with closing(sqlite3.connect(str(db_path))) as conn, conn:
        conn.execute(
            "CREATE VIRTUAL TABLE IF NOT EXISTS entities_fts USING fts5("
            "path UNINDEXED, name, content)"
        )
        conn.execute("DELETE FROM entities_fts WHERE path = ?", (path,))
        conn.execute(
            "INSERT INTO entities_fts(path, name, content) VALUES (?, ?, ?)",
            (path, name, text[:FTS_MAX_CHARS]),
        )


def delete_fts(db_path: Path, path: str) -> None:
    """Remove the FTS row for one path."""
    with closing(sqlite3.connect(str(db_path))) as conn:
        conn.execute("DELETE FROM entities_fts WHERE path = ?", (path,))
        conn.commit()


def prune_fts(db_path: Path, active_paths: set[str], path_prefixes: list[str] | None = None) -> int:
    """Remove FTS rows that no longer belong to an active graph entity."""
    prefixes = _normalize_prefixes(path_prefixes)
    with closing(sqlite3.connect(str(db_path))) as conn, conn:
        conn.execute(
            "CREATE VIRTUAL TABLE IF NOT EXISTS entities_fts USING fts5("
            "path UNINDEXED, name, content)"
        )
        rows = conn.execute("SELECT path FROM entities_fts").fetchall()
        removed = 0
        for (path,) in rows:
            if prefixes and not _path_in_scope(path, prefixes):
                continue
            if path not in active_paths or is_sensitive(path):
                conn.execute("DELETE FROM entities_fts WHERE path = ?", (path,))
                removed += 1
        return removed


def prune_vectors(
    entries: list[dict],
    active_paths: set[str],
    vectors_db_path: str | None = None,
    path_prefixes: list[str] | None = None,
) -> int:
    """Remove vector rows for deleted/dead files and for files that must not
    have vectors (sensitive, lockfiles) in the current scope."""
    prefixes = _normalize_prefixes(path_prefixes)
    removed = 0
    for entry in entries:
        path = entry["path"]
        if prefixes and not _path_in_scope(path, prefixes):
            continue
        if path in active_paths and is_embeddable(path):
            continue
        if delete_path_from_store(path, db_path=vectors_db_path):
            removed += 1
    return removed


def reconcile_lancedb_paths(
    db_path: Path,
    vectors_db_path: str | None = None,
    path_prefixes: list[str] | None = None,
) -> int:
    """Fix stale paths in lancedb after file renames.

    For each lancedb entry whose `path` is no longer present in SQLite,
    look for a SQLite entity with the same `content_hash`.  If exactly one
    such entity exists the lancedb row's path is updated in-place — no
    re-embedding needed.

    Returns the number of entries reconciled.
    """
    prefixes = _normalize_prefixes(path_prefixes)
    sqlite_entities = get_entities(db_path, prefixes)
    # hash → list of paths that currently hold that hash
    hash_to_paths: dict[str, list[str]] = {}
    sqlite_path_set: set[str] = set()
    for e in sqlite_entities:
        sqlite_path_set.add(e["path"])
        h = e.get("content_hash")
        if h:
            hash_to_paths.setdefault(h, []).append(e["path"])

    ldb_entries = get_all_entries(db_path=vectors_db_path)
    reconciled = 0
    for entry in ldb_entries:
        ldb_path = entry["path"]
        ldb_hash = entry["content_hash"]
        if not _path_in_scope(ldb_path, prefixes):
            continue
        if ldb_path in sqlite_path_set:
            continue  # still valid
        candidates = hash_to_paths.get(ldb_hash, [])
        if len(candidates) == 1:
            new_path = candidates[0]
            logger.info("reconcile lancedb path: %s → %s", ldb_path, new_path)
            if update_path_in_store(ldb_path, new_path, db_path=vectors_db_path):
                reconciled += 1
        elif len(candidates) == 0:
            logger.debug(
                "reconcile: no sqlite entity for lancedb entry %s — leaving stale", ldb_path
            )
        else:
            logger.debug(
                "reconcile: ambiguous (%d candidates) for lancedb entry %s — skipping",
                len(candidates),
                ldb_path,
            )
    if reconciled:
        logger.info("reconcile_lancedb_paths: %d path(s) updated", reconciled)
    return reconciled


def _flush_vectors(
    pending: list[tuple[str, str, str]],
    vectors_db_path: str | None,
    indexed_pairs: set[tuple[str, str]],
    stats: dict,
) -> None:
    """Embed and store the pending ``(path, text, hash)`` batch, then clear it."""
    if not pending:
        return
    try:
        index_files(list(pending), db_path=vectors_db_path)
    except Exception as e:
        logger.warning("error indexing %d file(s) (%s ...): %s", len(pending), pending[0][0], e)
        stats["errors"] += len(pending)
    else:
        for path, _text, content_hash in pending:
            indexed_pairs.add((path, content_hash))
            logger.info("indexed: %s", path)
        stats["indexed"] += len(pending)
    pending.clear()


def run_once(
    db_path: Path,
    *,
    vectors_db_path: str | None = None,
    path_prefixes: list[str] | None = None,
    no_text_cache: set[tuple[str, str]] | None = None,
) -> dict:
    """Index all entities not yet in vector store. Returns stats dict.

    ``no_text_cache`` holds ``(path, content_hash)`` pairs that had no
    extractable text (empty or binary files). Pass the same set on every call
    in watch mode so such files are read once per content version instead of
    on every cycle.
    """
    prefixes = _normalize_prefixes(path_prefixes)
    # Reconcile stale paths in lancedb (e.g. from rename/move operations).
    try:
        reconcile_lancedb_paths(db_path, vectors_db_path=vectors_db_path, path_prefixes=prefixes)
    except Exception as e:
        logger.warning("path reconciliation failed (non-fatal): %s", e)

    entities = get_entities(db_path, prefixes)
    active_paths = {e["path"] for e in entities}
    vector_entries = get_all_entries(db_path=vectors_db_path)
    pruned_vectors = prune_vectors(
        vector_entries,
        active_paths,
        vectors_db_path=vectors_db_path,
        path_prefixes=prefixes,
    )
    pruned_fts = prune_fts(db_path, active_paths, prefixes)
    if pruned_vectors or pruned_fts:
        logger.info("pruned %d vector row(s) and %d FTS row(s)", pruned_vectors, pruned_fts)
    if not entities:
        logger.info("no entities in graph")
        _index_routes(db_path, active_paths, prefixes)
        return {"total": 0, "indexed": 0, "skipped": 0, "errors": 0, "sensitive_skipped": 0}

    if no_text_cache is not None:
        no_text_cache.intersection_update((e["path"], e["content_hash"]) for e in entities)
    logger.info("indexing %d entities from graph", len(entities))
    # Track (path, content_hash) pairs, not bare hashes: index_file stores the
    # chunks of each path, so identical content at two paths must each be embedded.
    # Keying on hash alone would skip the second path and break scoped search.
    indexed_pairs = {(e["path"], e["content_hash"]) for e in vector_entries}
    fts_paths = get_fts_paths(db_path, prefixes)
    stats = {
        "total": len(entities),
        "indexed": 0,
        "skipped": 0,
        "errors": 0,
        "sensitive_skipped": 0,
    }

    no_text = no_text_map(db_path)
    relations_done: set[str] = set()
    pending: list[tuple[str, str, str]] = []
    for entity in entities:
        path = entity["path"]
        name = entity["name"]
        content_hash = entity["content_hash"]
        needs_vector = (path, content_hash) not in indexed_pairs
        needs_fts = path not in fts_paths

        if is_ignored(path):
            logger.debug("skipped (ignored path): %s", path)
            stats["skipped"] += 1
            continue

        if is_sensitive(path):
            reason = sensitive_reason(path)
            logger.info("skipped (sensitive): %s — %s", path, reason)
            stats["sensitive_skipped"] += 1
            continue

        if not is_embeddable(path):
            needs_vector = False  # lockfile: full-text only

        if needs_vector:
            # Key the vector by the bytes actually embedded: the graph hash can
            # lag behind the file, and search refreshes write the disk hash.
            # Only read the file when the graph says it is not indexed yet.
            content_hash = file_hash(path) or content_hash
            needs_vector = (path, content_hash) not in indexed_pairs

        if no_text.get(path) == content_hash:
            logger.debug("skipped (no text, marked): %s", path)
            stats["skipped"] += 1
            continue

        if not (needs_vector or needs_fts):
            logger.debug("skipped (already indexed and enriched): %s", path)
            stats["skipped"] += 1
            continue

        if no_text_cache is not None and (path, content_hash) in no_text_cache:
            logger.debug("skipped (no text, cached): %s", path)
            stats["skipped"] += 1
            continue

        text = extract_text(path, max_chars=FTS_MAX_CHARS)
        # Judged on the embedded head, as before the longer FTS text.
        if not text or not text[:MAX_CHARS].strip():
            logger.debug("skipped (no text): %s", path)
            stats["skipped"] += 1
            # Mark/cache only files that were actually read: an unreadable or
            # vanished file must be retried on the next cycle.
            if _readable_file(path):
                if not content_hash.startswith("size:"):
                    mark_no_text(db_path, path, content_hash)
                if no_text_cache is not None:
                    no_text_cache.add((path, content_hash))
            continue

        try:
            update_fts(db_path, path, name, text)
            fts_paths.add(path)
        except Exception as e:
            logger.warning("error updating FTS for %s: %s", path, e)
            stats["errors"] += 1
            continue

        if needs_vector:
            pending.append((path, text, content_hash))
            if len(pending) >= VECTOR_BATCH:
                _flush_vectors(pending, vectors_db_path, indexed_pairs, stats)
        else:
            logger.debug("vector up-to-date: %s", path)

        _refresh_relations(path, db_path)
        relations_done.add(path)

    _flush_vectors(pending, vectors_db_path, indexed_pairs, stats)
    if stats["indexed"] or pruned_vectors:
        try:
            compact(vectors_db_path)
        except Exception as e:
            logger.warning("vector store compaction failed (non-fatal): %s", e)
    _backfill_relations(db_path, entities, relations_done, prefixes)
    _index_routes(db_path, active_paths, prefixes)
    logger.info(
        "done: %d indexed, %d skipped, %d sensitive skipped, %d errors (total %d)",
        stats["indexed"],
        stats["skipped"],
        stats["sensitive_skipped"],
        stats["errors"],
        stats["total"],
    )
    return stats


def _refresh_relations(path: str, db_path: Path) -> None:
    """Replace the explicit import/reference edges going out of ``path``."""
    try:
        delete_relations_from(path, db_path=db_path)
        rels = extract_relations(path)
        if rels:
            upsert_relations(rels, db_path=db_path)
            logger.debug("relations: %d edges from %s", len(rels), path)
    except Exception as e:
        logger.debug("relation extraction failed for %s: %s", path, e)


def _backfill_relations(
    db_path: Path, entities: list[dict], done: set[str], prefixes: list[str]
) -> None:
    """Re-extract relations of unchanged files once after the extractor improves.

    Relations are otherwise extracted only for files being (re)indexed, so an
    index built by an older extractor would keep its old edges until each file
    changes. Done scopes are recorded per path prefix ("" for a full run), so
    a scoped watch indexer backfills its roots once, not on every cycle.
    """
    scopes = prefixes or [""]
    try:
        finished = relations_scopes_done(RELATIONS_VERSION, db_path=db_path)
    except Exception as e:
        logger.debug("relations version check failed: %s", e)
        return
    pending = [scope for scope in scopes if not any(_scope_covers(old, scope) for old in finished)]
    if not pending:
        return
    count = 0
    for entity in entities:
        path = entity["path"]
        if path in done or not _path_in_scope(path, [p for p in pending if p]):
            continue
        if is_ignored(path) or is_sensitive(path):
            continue
        _refresh_relations(path, db_path)
        count += 1
    mark_relations_done(pending, RELATIONS_VERSION, db_path=db_path)
    logger.info("relations re-extracted for %d unchanged file(s)", count)


def _scope_covers(outer: str, inner: str) -> bool:
    """A backfill of ``outer`` covered every file under ``inner``."""
    return outer == "" or inner == outer or inner.startswith(f"{outer}/")


def _readable_file(path: str) -> bool:
    """True for an existing regular file this process can read."""
    return os.path.isfile(path) and os.access(path, os.R_OK)


def vector_coverage(db_path: Path, path_prefixes: list[str] | None = None) -> dict:
    """Vector coverage for the entities in scope.

    ``vectors``: vector rows in scope. ``pending``: entities with text whose
    current content has no vector yet. ``not_embeddable``: entities without a
    vector that the indexer never embeds (ignored, sensitive, lockfile, empty
    or binary).
    Only entities without an up-to-date vector are read.
    """
    prefixes = _normalize_prefixes(path_prefixes)
    entries = [e for e in get_all_entries() if not prefixes or _path_in_scope(e["path"], prefixes)]
    indexed_pairs = {(e["path"], e["content_hash"]) for e in entries}
    pending = 0
    not_embeddable = 0
    for entity in get_entities(db_path, prefixes):
        path = entity["path"]
        if (path, entity["content_hash"]) in indexed_pairs:
            continue
        if is_ignored(path) or not is_embeddable(path):
            not_embeddable += 1
            continue
        text = extract_text(path)
        if text and text.strip():
            pending += 1
        else:
            not_embeddable += 1
    return {"vectors": len(entries), "pending": pending, "not_embeddable": not_embeddable}


def _index_routes(db_path: Path, active_paths: set[str], prefixes: list[str]) -> None:
    paths = sorted(
        path
        for path in active_paths
        if path.endswith(".py") and not is_ignored(path) and not is_sensitive(path)
    )
    roots = prefixes or (
        [os.path.commonpath([str(Path(path).parent) for path in paths])] if paths else []
    )
    if not roots:
        replace_route_index(db_path, [], [])
        return
    for root in roots:
        scoped_paths = [path for path in paths if _path_in_scope(path, [root])]
        records = discover_routes(Path(root), scoped_paths)
        replace_route_index(db_path, records, [root])


def main() -> None:
    logging.basicConfig(
        level=logging.INFO,
        format="%(asctime)s %(levelname)s %(name)s: %(message)s",
    )

    parser = argparse.ArgumentParser(description="Organon indexer")
    parser.add_argument(
        "--version",
        action="version",
        version=f"organon-indexer {indexer_version()}",
    )
    parser.add_argument(
        "--health",
        action="store_true",
        help="Validate that the indexer module and dependencies can be imported.",
    )
    parser.add_argument(
        "--db", help="SQLite DB path (default: $ORGANON_DB or $ORGANON_HOME/entities.db)"
    )
    parser.add_argument(
        "--watch", type=int, metavar="SECONDS", help="Run continuously every N seconds"
    )
    parser.add_argument(
        "--stats", action="store_true", help="Print vector count for the selected scope"
    )
    parser.add_argument(
        "--coverage",
        action="store_true",
        help="Print vector coverage for the selected scope as JSON",
    )
    parser.add_argument(
        "--path-prefix",
        action="append",
        dest="path_prefixes",
        help="Only index and reconcile files under this absolute workspace path. May be repeated.",
    )
    args = parser.parse_args()

    if args.health:
        print(health_line())
        return

    db_path = Path(args.db).expanduser() if args.db else default_db()
    if not db_path.exists():
        logger.error("DB not found: %s (run organon-core first)", db_path)
        return

    if args.stats:
        prefixes = _normalize_prefixes(args.path_prefixes)
        entries = get_all_entries()
        count = sum(1 for e in entries if not prefixes or _path_in_scope(e["path"], prefixes))
        print(count)
        return

    if args.coverage:
        print(json.dumps(vector_coverage(db_path, args.path_prefixes)))
        return

    if args.watch:
        logger.info("watch mode: every %ds. Ctrl+C to stop.", args.watch)
        no_text_cache: set[tuple[str, str]] = set()
        while True:
            run_once(db_path, path_prefixes=args.path_prefixes, no_text_cache=no_text_cache)
            time.sleep(args.watch)
    else:
        run_once(db_path, path_prefixes=args.path_prefixes)


if __name__ == "__main__":
    main()
