"""Local vector store using fastembed + lancedb."""

import logging
import os
import threading
import time
from pathlib import Path
from typing import Any

import pyarrow as pa

from ai.common.paths import default_vectors
from ai.common.sensitive import is_sensitive

logger = logging.getLogger(__name__)

TABLE_NAME = "entities"

# BAAI/bge-small-en-v1.5 — 384 dims, ~130MB, fast on CPU
DEFAULT_EMBED_MODEL = "BAAI/bge-small-en-v1.5"
EMBED_DIM = 384

_model = None  # lazy singleton
_model_name = None
_model_lock = threading.Lock()


def _get_model():
    global _model, _model_name
    model_name = os.environ.get("ORGANON_EMBED_MODEL", DEFAULT_EMBED_MODEL)
    if _model is None or _model_name != model_name:
        with _model_lock:
            # Re-check inside the lock in case another thread initialized it.
            if _model is None or _model_name != model_name:
                logger.info("loading embedding model: %s", model_name)
                from fastembed import TextEmbedding

                _model = TextEmbedding(model_name=model_name)
                _model_name = model_name
                logger.info("embedding model loaded")
    return _model


def _resolve_db_path(db_path: str | None = None) -> str:
    return db_path or default_vectors()


def _where_equals(column: str, value: str) -> str:
    """Build a LanceDB SQL predicate for a string-valued, internal column.

    LanceDB's filter APIs accept SQL-like expressions rather than bind
    parameters. Keep the column allowlisted and escape string literals in one
    place so paths and hashes cannot change the predicate structure.
    """
    if column not in {"path", "content_hash"}:
        raise ValueError(f"unsupported filter column: {column}")
    escaped = value.replace("'", "''")
    return f"{column} = '{escaped}'"


def _where_path_starts_with(prefix: str) -> str:
    """LanceDB predicate for paths under ``prefix`` (a plain string prefix,
    like ``str.startswith``), with the literal escaped as in ``_where_equals``."""
    escaped = prefix.replace("'", "''")
    return f"starts_with(path, '{escaped}')"


def _get_table(db_path: str | None = None):
    import lancedb

    path = Path(_resolve_db_path(db_path)).expanduser()
    path.mkdir(parents=True, exist_ok=True)
    db = lancedb.connect(str(path))

    try:
        return db.open_table(TABLE_NAME)
    except Exception:
        logger.info("creating lancedb table '%s' at %s", TABLE_NAME, path)
        schema = pa.schema(
            [
                pa.field("path", pa.utf8()),
                pa.field("content_hash", pa.utf8()),
                pa.field("text_preview", pa.utf8()),
                pa.field("vector", pa.list_(pa.float32(), EMBED_DIM)),
                pa.field("indexed_at", pa.int64()),
            ]
        )
        return db.create_table(TABLE_NAME, schema=schema)


def embed_text(text: str) -> list[float]:
    model = _get_model()
    embeddings = list(model.embed([text]))
    return embeddings[0].tolist()


def index_file(path: str, text: str, content_hash: str, db_path: str | None = None) -> None:
    """Embed and store a file. Skips only when this path already has this hash.

    Sensitive files are never stored, whatever the caller passes.
    """
    if is_sensitive(path):
        logger.debug("index_file: sensitive, not stored: %s", path)
        return
    table = _get_table(db_path)

    # Skip if this exact path is already indexed with the same hash. Identical
    # content in another workspace still gets its own row so scoped search works.
    try:
        where = f"{_where_equals('path', path)} AND {_where_equals('content_hash', content_hash)}"
        existing = table.search().where(where).limit(1).to_list()
        if existing:
            logger.debug("index_file: already indexed [%s]: %s", content_hash[:8], path)
            return
    except Exception as e:
        logger.debug("index_file: hash check failed: %s", e)

    # Remove old entry for this path (hash changed).
    try:
        table.delete(_where_equals("path", path))
        logger.debug("index_file: removed stale entry: %s", path)
    except Exception as e:
        logger.debug("index_file: delete failed (ok if new): %s", e)

    vector = embed_text(text)
    preview = text[:500].replace("\n", " ")

    table.add(
        [
            {
                "path": path,
                "content_hash": content_hash,
                "text_preview": preview,
                "vector": vector,
                "indexed_at": int(time.time()),
            }
        ]
    )
    logger.debug("index_file: indexed [%s]: %s", content_hash[:8], path)


def search(
    query: str,
    limit: int = 10,
    db_path: str | None = None,
    path_prefix: str | None = None,
) -> list[dict[str, Any]]:
    """Semantic search. Returns list of {path, score, text_preview, content_hash}.

    Args:
        query: Natural language query.
        limit: Max results returned.
        db_path: Vector store path.
        path_prefix: If set, only return files whose path starts with this prefix.
    """
    logger.debug("search: %r limit=%d prefix=%r", query, limit, path_prefix)
    table = _get_table(db_path)
    vector = embed_text(query)
    results = _vector_query(table, vector, limit, path_prefix)
    logger.debug("search: %d results", len(results))
    return results


def _vector_query(
    table, vector, limit: int, path_prefix: str | None, exclude: str | None = None
) -> list[dict[str, Any]]:
    """Nearest rows to ``vector``: one per path (newest), scoped, as result dicts.

    The scope is a prefilter, so a small scope inside a large index still gets
    its own nearest rows (filtering the global nearest rows afterwards could
    leave none). Over-fetches by one for the excluded path.
    """
    fetch_limit = limit + (1 if exclude else 0)
    query = table.search(vector)
    if path_prefix:
        query = query.where(_where_path_starts_with(path_prefix), prefilter=True)
    results = query.limit(fetch_limit).to_list()
    if exclude is not None:
        results = [r for r in results if r["path"] != exclude]
    if path_prefix:
        results = [r for r in results if r["path"].startswith(path_prefix)]
    return [
        {
            "path": r["path"],
            "score": float(1 - r.get("_distance", 0)),
            "text_preview": r["text_preview"],
            "content_hash": r["content_hash"],
        }
        for r in _newest_per_path(results)[:limit]
    ]


def _newest_per_path(rows: list[dict]) -> list[dict]:
    """Keep one row per path: the one with the newest ``indexed_at``.

    Concurrent writers (indexer, search refresh) can briefly leave two rows for
    one path; the newest is the current one. Order of first appearance is kept.
    """
    best: dict[str, dict] = {}
    order: list[str] = []
    for row in rows:
        path = row["path"]
        if path not in best:
            order.append(path)
            best[path] = row
        elif (row.get("indexed_at") or 0) > (best[path].get("indexed_at") or 0):
            best[path] = row
    return [best[path] for path in order]


def get_indexed_hashes(db_path: str | None = None) -> set[str]:
    """Return all content_hashes currently in the vector store."""
    try:
        table = _get_table(db_path)
        rows = table.search().select(["content_hash"]).limit(100_000).to_list()
        hashes = {r["content_hash"] for r in rows}
        logger.debug("get_indexed_hashes: %d hashes", len(hashes))
        return hashes
    except Exception as e:
        logger.warning("get_indexed_hashes failed: %s", e)
        return set()


def get_all_entries(db_path: str | None = None) -> list[dict]:
    """Return all (path, content_hash) pairs stored in the vector store."""
    try:
        table = _get_table(db_path)
        rows = (
            table.search()
            .select(["path", "content_hash", "indexed_at"])
            .limit(100_000)
            .to_list()
        )
        return [
            {"path": r["path"], "content_hash": r["content_hash"]}
            for r in _newest_per_path(rows)
        ]
    except Exception as e:
        logger.warning("get_all_entries failed: %s", e)
        return []


def search_by_path(
    path: str,
    limit: int = 10,
    db_path: str | None = None,
    path_prefix: str | None = None,
) -> list[dict[str, Any]]:
    """Find files similar to `path` using its existing vector embedding.

    The file must already be indexed. Returns list of
    {path, score, text_preview, content_hash}, excluding the query file itself.
    """
    logger.debug("search_by_path: %r limit=%d prefix=%r", path, limit, path_prefix)
    table = _get_table(db_path)

    try:
        rows = table.search().where(_where_equals("path", path)).limit(1).to_list()
    except Exception as e:
        logger.warning("search_by_path: lookup failed for %s: %s", path, e)
        return []

    if not rows:
        logger.info("search_by_path: path not indexed: %s", path)
        return []

    vector = rows[0]["vector"]
    results = _vector_query(table, vector, limit, path_prefix, exclude=path)
    logger.debug("search_by_path: %d results", len(results))
    return results


def update_path_in_store(old_path: str, new_path: str, db_path: str | None = None) -> bool:
    """Update the path field for a lancedb row whose path == old_path.

    Returns True if the update succeeded, False otherwise.
    """
    try:
        table = _get_table(db_path)
        table.update(where=_where_equals("path", old_path), values={"path": new_path})
        logger.debug("update_path_in_store: %s → %s", old_path, new_path)
        return True
    except Exception as e:
        logger.warning("update_path_in_store failed %s → %s: %s", old_path, new_path, e)
        return False


def delete_path_from_store(path: str, db_path: str | None = None) -> bool:
    """Remove every vector row for ``path``.

    Deletions are deliberately idempotent so the indexer can safely prune rows
    for files that were removed, archived, or became sensitive since the last
    indexing run.
    """
    try:
        table = _get_table(db_path)
        table.delete(_where_equals("path", path))
        logger.debug("delete_path_from_store: %s", path)
        return True
    except Exception as e:
        logger.warning("delete_path_from_store failed for %s: %s", path, e)
        return False
