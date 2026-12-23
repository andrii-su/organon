"""Unit tests for LanceDB predicate construction and model initialization."""

import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from types import SimpleNamespace

import pytest

from ai.embeddings import store


class FakeQuery:
    def __init__(self, table):
        self.table = table

    def where(self, expression, **_kwargs):
        self.table.filters.append(expression)
        return self

    def limit(self, count):
        self.table.limit_count = count
        return self

    def select(self, _columns):
        return self

    def to_list(self):
        return self.table.rows


class FakeTable:
    def __init__(self, rows=None):
        self.rows = rows or []
        self.filters = []
        self.deletes = []
        self.updates = []
        self.added = []
        self.limit_count = None

    def search(self, *_args, **_kwargs):
        return FakeQuery(self)

    def delete(self, expression):
        self.deletes.append(expression)

    def update(self, *, where, values):
        self.updates.append((where, values))

    def add(self, rows):
        self.added.extend(rows)


def test_where_equals_escapes_quotes_and_rejects_unknown_column():
    assert store._where_equals("path", "/tmp/a' OR path != '' --") == (
        "path = '/tmp/a'' OR path != '''' --'"
    )
    with pytest.raises(ValueError, match="unsupported filter column"):
        store._where_equals("name", "x")


def test_index_file_builds_escaped_predicates(monkeypatch):
    table = FakeTable()
    monkeypatch.setattr(store, "_get_table", lambda _db_path: table)
    monkeypatch.setattr(
        store, "embed_texts", lambda texts: [[0.0] * store.EMBED_DIM for _ in texts]
    )

    path = "/tmp/a' OR path != '' --.rs"
    content_hash = "hash' OR content_hash != '' --"
    store.index_file(path, "content", content_hash, db_path="unused")

    assert table.filters == [
        (
            f"{store._where_equals('path', path)} AND "
            f"{store._where_equals('content_hash', content_hash)}"
        ),
        store._where_equals("path", path),
    ]
    assert table.deletes == [store._where_equals("path", path)]
    assert table.added[0]["path"] == path
    assert table.added[0]["content_hash"] == content_hash


def test_index_file_skips_exact_existing_path_and_hash(monkeypatch):
    table = FakeTable(rows=[{"path": "/tmp/repeat.rs", "content_hash": "same-hash"}])
    monkeypatch.setattr(store, "_get_table", lambda _db_path: table)
    monkeypatch.setattr(
        store,
        "embed_texts",
        lambda _texts: pytest.fail("existing index entry should not be re-embedded"),
    )

    store.index_file("/tmp/repeat.rs", "content", "same-hash", db_path="unused")

    assert table.deletes == []
    assert table.added == []


def test_search_by_path_and_update_escape_quotes(monkeypatch):
    table = FakeTable(
        rows=[
            {
                "path": "/tmp/it's indexed.rs",
                "vector": [0.0] * store.EMBED_DIM,
                "text_preview": "source",
                "_distance": 0.0,
            }
        ]
    )
    monkeypatch.setattr(store, "_get_table", lambda _db_path: table)
    path = "/tmp/it's indexed.rs"

    store.search_by_path(path, db_path="unused")
    assert table.filters == [
        store._where_equals("path", path),
        f"NOT ({store._where_equals('path', path)})",
    ]

    assert store.update_path_in_store(path, "/tmp/new.rs", db_path="unused")
    assert table.deletes == [store._where_equals("path", "/tmp/new.rs")]
    assert table.updates == [(store._where_equals("path", path), {"path": "/tmp/new.rs"})]


def test_model_is_initialized_once_under_concurrent_calls(monkeypatch):
    constructor_calls = 0
    calls_lock = threading.Lock()
    model = object()

    def create_model(*, model_name):
        nonlocal constructor_calls
        with calls_lock:
            constructor_calls += 1
        time.sleep(0.02)
        assert model_name == "test-model"
        return model

    monkeypatch.setitem(sys.modules, "fastembed", SimpleNamespace(TextEmbedding=create_model))
    monkeypatch.setenv("ORGANON_EMBED_MODEL", "test-model")
    monkeypatch.setattr(store, "_model", None)
    monkeypatch.setattr(store, "_model_name", None)

    with ThreadPoolExecutor(max_workers=8) as executor:
        models = list(executor.map(lambda _index: store._get_model(), range(8)))

    assert constructor_calls == 1
    assert all(result is model for result in models)


def _seed_rows(vec_dir, rows):
    table = store._get_table(str(vec_dir))
    table.add(
        [
            {
                "path": path,
                "content_hash": content_hash,
                "text_preview": path,
                "vector": [1.0] + [0.0] * (store.EMBED_DIM - 1),
                "indexed_at": indexed_at,
            }
            for path, content_hash, indexed_at in rows
        ]
    )


def test_search_dedupes_by_path_keeping_newest(monkeypatch, tmp_path):
    vec = tmp_path / "vec"
    _seed_rows(vec, [("/a.py", "old", 1), ("/a.py", "new", 2), ("/b.py", "b", 1)])
    monkeypatch.setattr(store, "embed_text", lambda _t: [1.0] + [0.0] * (store.EMBED_DIM - 1))

    rows = store.search("q", limit=10, db_path=str(vec))

    a_rows = [r for r in rows if r["path"] == "/a.py"]
    assert len(a_rows) == 1
    assert a_rows[0]["content_hash"] == "new"
    assert all("content_hash" in r for r in rows)


def test_get_all_entries_dedupes_by_path_keeping_newest(tmp_path):
    vec = tmp_path / "vec"
    _seed_rows(vec, [("/a.py", "old", 1), ("/a.py", "new", 2)])

    entries = store.get_all_entries(db_path=str(vec))

    assert entries == [{"path": "/a.py", "content_hash": "new"}]


def test_search_by_path_dedupes_and_excludes_seed(tmp_path):
    vec = tmp_path / "vec"
    _seed_rows(
        vec, [("/seed.py", "s", 1), ("/a.py", "old", 1), ("/a.py", "new", 2), ("/b.py", "b", 1)]
    )

    rows = store.search_by_path("/seed.py", limit=10, db_path=str(vec))

    paths = [r["path"] for r in rows]
    assert "/seed.py" not in paths
    assert paths.count("/a.py") == 1
    assert next(r for r in rows if r["path"] == "/a.py")["content_hash"] == "new"


def test_index_file_never_stores_sensitive_files(monkeypatch):
    table = FakeTable()
    monkeypatch.setattr(store, "_get_table", lambda _db_path: table)
    monkeypatch.setattr(
        store, "embed_texts", lambda _texts: pytest.fail("sensitive file must not be embedded")
    )

    store.index_file("/repo/prod.env", "API_KEY=zzz", "h", db_path="unused")

    assert table.added == []


@pytest.mark.parametrize(
    "name",
    ["uv.lock", "Cargo.lock", "package-lock.json", "pnpm-lock.yaml", "yarn.lock", "poetry.lock"],
)
def test_lockfiles_are_never_embedded(monkeypatch, name):
    table = FakeTable()
    monkeypatch.setattr(store, "_get_table", lambda _db_path: table)
    monkeypatch.setattr(
        store, "embed_texts", lambda _texts: pytest.fail("lockfile must not be embedded")
    )

    assert not store.is_embeddable(f"/repo/sub/{name}")
    store.index_file(f"/repo/sub/{name}", "name = 'x'\nversion = '1'", "h", db_path="unused")

    assert table.added == []


def test_files_named_like_lockfiles_are_embeddable():
    assert store.is_embeddable("/repo/uv.lock.md")
    assert store.is_embeddable("/repo/docs/Cargo.toml")
    assert not store.is_embeddable("/repo/.env")


def test_scoped_search_finds_hits_outside_the_global_nearest(monkeypatch, tmp_path):
    """A small scope inside a large index: the nearest rows overall are all
    outside the scope, yet the scope's own rows must still be returned."""
    near = [1.0] + [0.0] * (store.EMBED_DIM - 1)
    far = [0.0, 1.0] + [0.0] * (store.EMBED_DIM - 2)
    table = store._get_table(str(tmp_path / "vec"))
    rows = [(f"/home/me/other/{i}.md", near) for i in range(60)]
    rows += [
        ("/home/me/proj/a.rs", far),
        ("/home/me/proj/b.rs", far),
        ("/home/me/proj'x/c.rs", far),
    ]
    table.add(
        [
            {"path": p, "content_hash": p, "text_preview": p, "vector": v, "indexed_at": 1}
            for p, v in rows
        ]
    )
    monkeypatch.setattr(store, "embed_text", lambda _t: near)

    hits = store.search("q", limit=5, db_path=str(tmp_path / "vec"), path_prefix="/home/me/proj/")
    assert sorted(h["path"] for h in hits) == ["/home/me/proj/a.rs", "/home/me/proj/b.rs"]

    quoted = store.search(
        "q", limit=5, db_path=str(tmp_path / "vec"), path_prefix="/home/me/proj'x/"
    )
    assert [h["path"] for h in quoted] == ["/home/me/proj'x/c.rs"]

    similar = store.search_by_path(
        "/home/me/proj/a.rs", limit=5, db_path=str(tmp_path / "vec"), path_prefix="/home/me/proj/"
    )
    assert [h["path"] for h in similar] == ["/home/me/proj/b.rs"]


# ── chunked embeddings ────────────────────────────────────────────────────────

NEAR = [1.0] + [0.0] * (store.EMBED_DIM - 1)
FAR = [0.0, 1.0] + [0.0] * (store.EMBED_DIM - 2)


def _truncating_embedder(texts):
    """Like the real model, which reads only the start of a text (512 tokens)."""
    return [NEAR if "needle" in text[:2000] else FAR for text in texts]


def _functions(count: int, body: str = "    x = 1\n") -> str:
    return "".join(f"def f{i}():\n{body * 8}\n" for i in range(count))


def test_chunks_cover_the_text_and_end_after_blank_lines():
    text = _functions(200)

    chunks = store.chunk_text(text)

    assert len(chunks) > 1
    assert "".join(chunks) == text
    assert all(store.CHUNK_MIN_CHARS <= len(chunk) <= store.CHUNK_CHARS for chunk in chunks[:-1])
    assert all(chunk.endswith("\n\n") for chunk in chunks[:-1])


def test_an_edit_changes_only_the_chunks_around_it():
    before = _functions(200)
    after = before.replace("def f100():\n", "def f100():\n    added = 2\n")

    old, new = store.chunk_text(before), store.chunk_text(after)

    assert len(set(new) - set(old)) == 1


def test_chunks_cut_a_long_line_and_stop_at_the_cap():
    chunks = store.chunk_text("x" * (store.CHUNK_CHARS * (store.MAX_CHUNKS + 10)))

    assert len(chunks) == store.MAX_CHUNKS
    assert all(len(chunk) == store.CHUNK_CHARS for chunk in chunks)


def test_chunks_leave_out_whitespace_and_keep_short_text_whole():
    assert store.chunk_text("short file\n") == ["short file\n"]
    assert store.chunk_text("") == []
    assert all(chunk.strip() for chunk in store.chunk_text("a\n" + " \n" * 3_000 + "b\n"))


def test_reindexing_an_edited_file_embeds_only_its_changed_chunks(monkeypatch, tmp_path):
    vec = str(tmp_path / "vec")
    embedded: list[str] = []

    def embed(texts):
        embedded.extend(texts)
        return [NEAR for _ in texts]

    monkeypatch.setattr(store, "embed_texts", embed)
    before = _functions(200)
    store.index_files([("/repo/big.py", before, "v1")], db_path=vec)
    first = len(embedded)
    embedded.clear()

    after = before.replace("def f100():\n", "def f100():\n    added = 2\n")
    store.index_files([("/repo/big.py", after, "v2")], db_path=vec)

    assert first == len(store.chunk_text(before)) > 10
    assert len(embedded) == 1 and "added = 2" in embedded[0]
    rows = store._get_table(vec).search().limit(1_000).to_list()
    assert {row["content_hash"] for row in rows} == {"v2"}
    assert len(rows) == len(store.chunk_text(after))


def test_index_files_writes_one_row_per_chunk(monkeypatch):
    table = FakeTable()
    monkeypatch.setattr(store, "_get_table", lambda _db_path: table)
    monkeypatch.setattr(store, "embed_texts", lambda texts: [NEAR for _ in texts])
    text = _functions(100)

    written = store.index_files([("/repo/big.rs", text, "h")], db_path="unused")

    assert written == 1
    assert len(table.added) == len(store.chunk_text(text)) > 1
    assert {row["path"] for row in table.added} == {"/repo/big.rs"}
    assert {row["content_hash"] for row in table.added} == {"h"}
    assert table.added[1]["text_preview"] != table.added[0]["text_preview"]


def test_a_topic_deep_in_a_large_file_is_found(monkeypatch, tmp_path):
    """One vector per file described only its head; the deep chunk must match."""
    vec = str(tmp_path / "vec")
    monkeypatch.setattr(store, "embed_texts", _truncating_embedder)
    big = "".join(f"use crate::m{i};\n" for i in range(400)) + "fn needle() {}\n"
    store.index_files(
        [("/repo/big.rs", big, "b"), ("/repo/small.rs", "fn other() {}\n", "s")], db_path=vec
    )
    monkeypatch.setattr(store, "embed_text", lambda _q: NEAR)

    hits = store.search("needle", limit=5, db_path=vec)

    assert [hit["path"] for hit in hits] == ["/repo/big.rs", "/repo/small.rs"]
    assert hits[0]["text_preview"] != big[:500].replace("\n", " ")
    assert [entry["path"] for entry in store.get_all_entries(db_path=vec)].count(
        "/repo/big.rs"
    ) == 1


def test_similar_files_use_the_mean_of_the_seed_chunks(tmp_path):
    table = store._get_table(str(tmp_path / "vec"))
    both = [2**-0.5, 2**-0.5] + [0.0] * (store.EMBED_DIM - 2)
    rows = [("/seed.md", NEAR), ("/seed.md", FAR), ("/near.md", NEAR), ("/both.md", both)]
    table.add(
        [
            {"path": p, "content_hash": p, "text_preview": p, "vector": v, "indexed_at": 1}
            for p, v in rows
        ]
    )

    similar = store.search_by_path("/seed.md", limit=2, db_path=str(tmp_path / "vec"))

    assert [hit["path"] for hit in similar] == ["/both.md", "/near.md"]


def test_the_one_vector_per_file_table_is_dropped(tmp_path):
    import lancedb

    db = lancedb.connect(str(tmp_path / "vec"))
    db.create_table(store.LEGACY_TABLE_NAME, data=[{"path": "/old.rs", "vector": NEAR}])

    store._get_table(str(tmp_path / "vec"))

    db = lancedb.connect(str(tmp_path / "vec"))
    db.open_table(store.TABLE_NAME)
    with pytest.raises(ValueError, match="not found"):
        db.open_table(store.LEGACY_TABLE_NAME)


def _seed_vectors(vec_dir, rows):
    store._get_table(str(vec_dir)).add(
        [
            {"path": p, "content_hash": p, "text_preview": p, "vector": v, "indexed_at": 1}
            for p, v in rows
        ]
    )


def _near(weight: float) -> list[float]:
    """Unit vector at an angle from NEAR: smaller weight, farther away."""
    return [weight, (1 - weight**2) ** 0.5] + [0.0] * (store.EMBED_DIM - 2)


def test_a_file_with_many_matching_chunks_leaves_room_for_other_files(monkeypatch, tmp_path):
    big = [("/repo/big.md", NEAR)] * store.MAX_CHUNKS
    others = [(f"/repo/f{i}.md", _near(0.9 - i / 100)) for i in range(10)]
    _seed_vectors(tmp_path / "vec", big + others)
    monkeypatch.setattr(store, "embed_text", lambda _q: NEAR)

    hits = store.search("q", limit=10, db_path=str(tmp_path / "vec"))

    assert [h["path"] for h in hits] == ["/repo/big.md"] + [p for p, _v in others[:9]]


def test_similar_files_to_a_large_file_are_not_crowded_out_by_its_chunks(tmp_path):
    seed = [("/repo/seed.rs", NEAR)] * store.MAX_CHUNKS
    others = [(f"/repo/f{i}.rs", _near(0.9 - i / 100)) for i in range(12)]
    _seed_vectors(tmp_path / "vec", seed + others)

    similar = store.search_by_path("/repo/seed.rs", limit=10, db_path=str(tmp_path / "vec"))

    assert [h["path"] for h in similar] == [p for p, _v in others[:10]]


def test_renaming_onto_an_embedded_path_keeps_one_set_of_chunks(tmp_path):
    _seed_vectors(tmp_path / "vec", [("/old.rs", NEAR)] * 3 + [("/new.rs", FAR)] * 2)

    assert store.update_path_in_store("/old.rs", "/new.rs", db_path=str(tmp_path / "vec"))

    rows = store._get_table(str(tmp_path / "vec")).search().limit(100).to_list()
    assert sorted(r["content_hash"] for r in rows) == ["/old.rs"] * 3
