"""Local vector store using fastembed + lancedb."""

import hashlib
import logging
import math
import os
import threading
import time
from pathlib import Path
from typing import Any

import pyarrow as pa

from ai.common.paths import default_vectors
from ai.common.sensitive import is_sensitive

logger = logging.getLogger(__name__)

# One row per chunk of a file (several rows share a path).
# Lockfiles are long, generated and mostly hashes: about 10% of this repo's
# chunks, and never what a semantic query is after. They stay in full-text
# search (an exact package name or version still finds them).
LOCKFILE_NAMES = frozenset(
    {
        "uv.lock",
        "Cargo.lock",
        "package-lock.json",
        "pnpm-lock.yaml",
        "yarn.lock",
        "poetry.lock",
    }
)


def is_lockfile(path: str | Path) -> bool:
    """True for a dependency lockfile (``LOCKFILE_NAMES``), by file name."""
    return Path(path).name in LOCKFILE_NAMES


def is_embeddable(path: str | Path) -> bool:
    """Whether ``path`` may get vectors: not sensitive and not a lockfile."""
    return not is_sensitive(path) and not is_lockfile(path)


TABLE_NAME = "chunks"
# Older versions kept one vector per file, of its first ~512 tokens only, in
# this table. It is dropped when the chunk table is created, so every file is
# embedded again on the next index run.
LEGACY_TABLE_NAME = "entities"

# BAAI/bge-small-en-v1.5 — 384 dims, ~130MB, fast on CPU
DEFAULT_EMBED_MODEL = "BAAI/bge-small-en-v1.5"
EMBED_DIM = 384
# Texts per ONNX call when embedding a batch of files.
EMBED_BATCH = 16

# A file is embedded as chunks, so a topic deep inside a large file is found:
# the model reads only the first 512 tokens of each text, and one vector per
# file described its head only. A file ranks as its best chunk.
#
# Chunks end after a blank line once they hold CHUNK_MIN_CHARS (a hard cut at
# CHUNK_CHARS, about 400 tokens of code, otherwise). The cut points depend on
# the text, not on offsets, so an edit changes only the chunks around it, and
# re-indexing an edited file embeds just those (vectors are reused by chunk
# hash). That keeps the query-time refresh of a large file cheap.
CHUNK_MIN_CHARS = 600
CHUNK_CHARS = 1_500
# Chunks embedded per file (roughly 100,000 characters); the rest of a larger
# file is still found by full-text search.
MAX_CHUNKS = 96
# Nearest rows fetched per wanted file: several chunks of one file can be
# among the nearest rows, and they collapse into one hit.
CHUNK_FANOUT = 8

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
                pa.field("chunk_hash", pa.utf8()),
            ]
        )
        # exist_ok: a search refresh and the indexer may create it at once.
        table = db.create_table(TABLE_NAME, schema=schema, exist_ok=True)
        try:
            db.open_table(LEGACY_TABLE_NAME)
        except Exception:
            return table
        logger.info(
            "dropping the one-vector-per-file table '%s': files are embedded "
            "again, in chunks, on the next index run",
            LEGACY_TABLE_NAME,
        )
        try:
            db.drop_table(LEGACY_TABLE_NAME)
        except ValueError:
            logger.debug("legacy table already dropped by another process")
        return table


def chunk_text(text: str) -> list[str]:
    """Split ``text`` into chunks to embed, at most ``MAX_CHUNKS``.

    A chunk ends after a blank line once it has ``CHUNK_MIN_CHARS``, or at the
    last line end before ``CHUNK_CHARS`` (a longer line is cut). Lines stay
    whole otherwise; whitespace-only chunks are left out.
    """
    chunks: list[str] = []
    current: list[str] = []
    size = 0

    def flush() -> None:
        nonlocal size
        chunk = "".join(current)
        if chunk.strip():
            chunks.append(chunk)
        current.clear()
        size = 0

    for line in text.splitlines(keepends=True):
        while len(line) > CHUNK_CHARS - size:
            if size:
                flush()
                continue
            current.append(line[:CHUNK_CHARS])
            line = line[CHUNK_CHARS:]
            size = CHUNK_CHARS
            flush()
        current.append(line)
        size += len(line)
        if size >= CHUNK_MIN_CHARS and not line.strip():
            flush()
        if len(chunks) >= MAX_CHUNKS:
            return chunks[:MAX_CHUNKS]
    flush()
    return chunks[:MAX_CHUNKS]


def _chunk_hash(chunk: str) -> str:
    return hashlib.blake2b(chunk.encode(), digest_size=16).hexdigest()


def embed_texts(texts: list[str]) -> list[list[float]]:
    """Embed many texts in one model call (ONNX batches them)."""
    if not texts:
        return []
    model = _get_model()
    return [e.tolist() for e in model.embed(texts, batch_size=EMBED_BATCH)]


def embed_text(text: str) -> list[float]:
    return embed_texts([text])[0]


def _where_all(predicates: list[str]) -> str:
    """AND of predicates; a single predicate is returned unchanged."""
    if len(predicates) == 1:
        return predicates[0]
    return " AND ".join(f"({p})" for p in predicates)


def _where_any(predicates: list[str]) -> str:
    """OR of predicates; a single predicate is returned unchanged."""
    if len(predicates) == 1:
        return predicates[0]
    return " OR ".join(f"({p})" for p in predicates)


def index_file(path: str, text: str, content_hash: str, db_path: str | None = None) -> None:
    """Embed and store one file. See `index_files`."""
    index_files([(path, text, content_hash)], db_path=db_path)


def index_files(items: list[tuple[str, str, str]], db_path: str | None = None) -> int:
    """Embed and store ``(path, text, content_hash)`` items; return how many files were written.

    Each file is stored as one row per chunk (see `chunk_text`).

    One embedding call and one table write for the whole batch: every LanceDB
    write adds a data fragment, and many small fragments slow down search.
    Items whose path already has this hash are skipped. Sensitive files are
    never stored, and neither are lockfiles (`is_embeddable`), whatever the
    caller passes. For a path given twice, the last
    item wins.
    """
    latest: dict[str, tuple[str, str]] = {}
    for path, text, content_hash in items:
        if not is_embeddable(path):
            logger.debug("index_files: sensitive or lockfile, not stored: %s", path)
            continue
        latest[path] = (text, content_hash)
    if not latest:
        return 0
    table = _get_table(db_path)

    # Skip paths already indexed with the same hash. Identical content in
    # another workspace still gets its own row so scoped search works.
    pairs = [
        f"{_where_equals('path', path)} AND {_where_equals('content_hash', content_hash)}"
        for path, (_text, content_hash) in latest.items()
    ]
    try:
        existing = table.search().where(_where_any(pairs)).limit(len(pairs) * MAX_CHUNKS).to_list()
        for row in existing:
            if latest.get(row["path"], (None, None))[1] == row["content_hash"]:
                logger.debug("index_files: already indexed: %s", row["path"])
                del latest[row["path"]]
    except Exception as e:
        logger.debug("index_files: hash check failed: %s", e)
    if not latest:
        return 0

    paths = list(latest)
    chunks = [
        (path, content_hash, chunk, _chunk_hash(chunk))
        for path, (text, content_hash) in latest.items()
        for chunk in chunk_text(text)
    ]
    # Chunks an edit left unchanged keep their vectors.
    known = _vectors_by_chunk_hash(table, paths)
    new_texts = {
        chunk_hash: chunk for _p, _h, chunk, chunk_hash in chunks if chunk_hash not in known
    }
    known.update(zip(new_texts, embed_texts(list(new_texts.values())), strict=True))
    logger.debug("index_files: %d chunk(s), %d embedded", len(chunks), len(new_texts))

    # Remove old rows for these paths (hash changed).
    try:
        table.delete(_where_any([_where_equals("path", path) for path in paths]))
    except Exception as e:
        logger.debug("index_files: delete failed (ok if new): %s", e)
    if not chunks:
        return 0
    now = int(time.time())
    table.add(
        [
            {
                "path": path,
                "content_hash": content_hash,
                "text_preview": chunk[:500].replace("\n", " "),
                "vector": known[chunk_hash],
                "indexed_at": now,
                "chunk_hash": chunk_hash,
            }
            for path, content_hash, chunk, chunk_hash in chunks
        ]
    )
    written = len({path for path, _hash, _chunk, _chunk_hash in chunks})
    logger.debug("index_files: wrote %d file(s), %d chunk(s)", written, len(chunks))
    return written


def _vectors_by_chunk_hash(table, paths: list[str]) -> dict[str, list[float]]:
    """Stored vectors of ``paths``' current chunks, by chunk hash."""
    try:
        rows = (
            table.search()
            .where(_where_any([_where_equals("path", path) for path in paths]))
            .select(["chunk_hash", "vector"])
            .limit(len(paths) * 2 * MAX_CHUNKS)
            .to_list()
        )
    except Exception as e:
        logger.debug("index_files: no vectors to reuse: %s", e)
        return {}
    return {row["chunk_hash"]: list(row["vector"]) for row in rows if row.get("chunk_hash")}


def compact(db_path: str | None = None) -> None:
    """Merge small data fragments and drop superseded versions of the table.

    Every write (index, refresh, delete) leaves a fragment or a version
    behind; compacting after an indexing run keeps search fast.
    """
    from datetime import timedelta

    table = _get_table(db_path)
    table.optimize(cleanup_older_than=timedelta(minutes=10))


def search(
    query: str,
    limit: int = 10,
    db_path: str | None = None,
    path_prefix: str | None = None,
) -> list[dict[str, Any]]:
    """Semantic search. Returns list of {path, score, text_preview, content_hash}.

    A file scores as its best chunk; ``text_preview`` is the start of that chunk.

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

    The scope and the excluded path are prefilters, so a small scope inside a
    large index still gets its own nearest rows, and a large excluded file's
    chunks cannot fill the fetch. A file's chunks collapse into one hit, so
    the fetch doubles (from ``CHUNK_FANOUT`` rows per wanted file, up to
    ``MAX_CHUNKS``) until it holds ``limit`` files or the table runs out.
    """
    predicates = []
    if path_prefix:
        predicates.append(_where_path_starts_with(path_prefix))
    if exclude is not None:
        predicates.append(f"NOT ({_where_equals('path', exclude)})")
    fetch_limit = max(limit, 1) * CHUNK_FANOUT
    while True:
        query = table.search(vector)
        if predicates:
            query = query.where(_where_all(predicates), prefilter=True)
        fetched = query.limit(fetch_limit).to_list()
        results = [
            r
            for r in fetched
            if r["path"] != exclude and (not path_prefix or r["path"].startswith(path_prefix))
        ]
        rows = _newest_per_path(results)
        if (
            len(rows) >= limit
            or len(fetched) < fetch_limit
            or fetch_limit >= max(limit, 1) * MAX_CHUNKS
        ):
            break
        fetch_limit *= 2
    return [
        {
            "path": r["path"],
            "score": float(1 - r.get("_distance", 0)),
            "text_preview": r["text_preview"],
            "content_hash": r["content_hash"],
        }
        for r in rows[:limit]
    ]


def _newest_per_path(rows: list[dict]) -> list[dict]:
    """Keep one row per path: the one with the newest ``indexed_at``.

    Concurrent writers (indexer, search refresh) can briefly leave two versions
    of one path; the newest is the current one. Among rows of one version (the
    chunks of a file) the first wins, which in search results is the nearest.
    Order of first appearance is kept.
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


def _all_rows(table) -> int:
    """Row limit that reads the whole table (a file has one row per chunk)."""
    return max(table.count_rows(), 1)


def get_indexed_hashes(db_path: str | None = None) -> set[str]:
    """Return all content_hashes currently in the vector store."""
    try:
        table = _get_table(db_path)
        rows = table.search().select(["content_hash"]).limit(_all_rows(table)).to_list()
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
            .limit(_all_rows(table))
            .to_list()
        )
        return [
            {"path": r["path"], "content_hash": r["content_hash"]} for r in _newest_per_path(rows)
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

    The file must already be indexed; its chunk vectors are averaged into one
    query vector. Returns list of {path, score, text_preview, content_hash},
    excluding the query file itself.
    """
    logger.debug("search_by_path: %r limit=%d prefix=%r", path, limit, path_prefix)
    table = _get_table(db_path)

    try:
        rows = table.search().where(_where_equals("path", path)).limit(2 * MAX_CHUNKS).to_list()
    except Exception as e:
        logger.warning("search_by_path: lookup failed for %s: %s", path, e)
        return []

    if not rows:
        logger.info("search_by_path: path not indexed: %s", path)
        return []

    newest = max(row.get("indexed_at") or 0 for row in rows)
    vector = _mean_vector(
        [list(row["vector"]) for row in rows if (row.get("indexed_at") or 0) == newest]
    )
    results = _vector_query(table, vector, limit, path_prefix, exclude=path)
    logger.debug("search_by_path: %d results", len(results))
    return results


def _mean_vector(vectors: list[list[float]]) -> list[float]:
    """Average of ``vectors``, scaled to unit length (the model's vectors are)."""
    mean = [sum(column) / len(vectors) for column in zip(*vectors, strict=True)]
    norm = math.sqrt(sum(x * x for x in mean))
    return [x / norm for x in mean] if norm else mean


def update_path_in_store(old_path: str, new_path: str, db_path: str | None = None) -> bool:
    """Update the path field of every lancedb row (chunk) whose path == old_path.

    Rows already stored for ``new_path`` (a search refresh may have embedded
    it) are removed first: two sets of chunks for one path would never be
    cleaned up, since the path's hash already matches.
    Returns True if the update succeeded, False otherwise.
    """
    try:
        table = _get_table(db_path)
        if new_path != old_path:
            table.delete(_where_equals("path", new_path))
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
