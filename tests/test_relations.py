"""Tests for ai/relations/ — extraction and graph store."""
import sqlite3
from pathlib import Path

from ai.relations.extract import extract_relations
from ai.relations.store import get_graph, get_relations, upsert_relations

# ── helpers ───────────────────────────────────────────────────────────────────

def _make_db(tmp_path: Path) -> Path:
    """Create a minimal entities.db with relationships table."""
    db = tmp_path / "entities.db"
    conn = sqlite3.connect(str(db))
    conn.execute("""
        CREATE TABLE relationships (
            from_path TEXT NOT NULL,
            to_path   TEXT NOT NULL,
            kind      TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (from_path, to_path, kind)
        )
    """)
    conn.commit()
    conn.close()
    return db


# ── extraction tests ──────────────────────────────────────────────────────────

def test_extract_python_import(tmp_path):
    # Create a real sibling module
    target = tmp_path / "utils.py"
    target.write_text("# utils")

    src = tmp_path / "main.py"
    src.write_text("from utils import helper\n")

    rels = extract_relations(str(src))
    to_paths = [r[1] for r in rels]
    assert str(target.resolve()) in to_paths
    assert all(r[2] == "imports" for r in rels)


def test_extract_rs_mod(tmp_path):
    # Create sibling scanner.rs
    scanner = tmp_path / "scanner.rs"
    scanner.write_text("// scanner")

    src = tmp_path / "lib.rs"
    src.write_text("mod scanner;\n")

    rels = extract_relations(str(src))
    to_paths = [r[1] for r in rels]
    assert str(scanner.resolve()) in to_paths
    assert all(r[2] == "mod" for r in rels)


def test_extract_rs_mod_subdir(tmp_path):
    # mod foo; → foo/mod.rs
    subdir = tmp_path / "foo"
    subdir.mkdir()
    mod_rs = subdir / "mod.rs"
    mod_rs.write_text("// foo mod")

    src = tmp_path / "lib.rs"
    src.write_text("mod foo;\n")

    rels = extract_relations(str(src))
    to_paths = [r[1] for r in rels]
    assert str(mod_rs.resolve()) in to_paths


def test_extract_ts_relative_import(tmp_path):
    target = tmp_path / "utils.ts"
    target.write_text("export const x = 1;")

    src = tmp_path / "index.ts"
    src.write_text('import { x } from "./utils";\n')

    rels = extract_relations(str(src))
    to_paths = [r[1] for r in rels]
    assert str(target.resolve()) in to_paths


def test_extract_python_relative_same_package(tmp_path):
    # from . import utils  →  sibling utils.py
    utils = tmp_path / "utils.py"
    utils.write_text("# utils")

    src = tmp_path / "main.py"
    src.write_text("from . import utils\n")

    rels = extract_relations(str(src))
    # relative import "from . import utils" — utils.py in same dir
    to_paths = [r[1] for r in rels]
    assert str(utils.resolve()) in to_paths


def test_extract_python_relative_parent(tmp_path):
    # from ..common import foo  →  ../common/foo.py
    common = tmp_path / "common"
    common.mkdir()
    foo = common / "foo.py"
    foo.write_text("# foo")

    subpkg = tmp_path / "sub"
    subpkg.mkdir()
    src = subpkg / "main.py"
    src.write_text("from ..common import foo\n")

    rels = extract_relations(str(src))
    to_paths = [r[1] for r in rels]
    assert str(foo.resolve()) in to_paths


def test_extract_unresolvable_skipped(tmp_path):
    src = tmp_path / "main.py"
    src.write_text("from nonexistent_package import something\n")

    rels = extract_relations(str(src))
    # nonexistent_package can't be resolved → should be empty
    assert rels == []


def test_extract_ts_skips_node_modules(tmp_path):
    src = tmp_path / "app.ts"
    src.write_text('import React from "react";\n')

    rels = extract_relations(str(src))
    # "react" is not relative → skipped
    assert rels == []


def test_extract_unsupported_extension(tmp_path):
    src = tmp_path / "config.yaml"
    src.write_text("key: value\n")
    rels = extract_relations(str(src))
    assert rels == []


# ── store tests ───────────────────────────────────────────────────────────────

def test_upsert_and_get_relations(tmp_path):
    db = _make_db(tmp_path)
    rels = [("/a.py", "/b.py", "imports"), ("/a.py", "/c.py", "imports")]
    upsert_relations(rels, db_path=db)

    result = get_relations("/a.py", db_path=db)
    assert len(result) == 2
    froms = {r["from"] for r in result}
    tos   = {r["to"]   for r in result}
    assert froms == {"/a.py"}
    assert tos   == {"/b.py", "/c.py"}


def test_upsert_idempotent(tmp_path):
    db = _make_db(tmp_path)
    rel = [("/x.rs", "/y.rs", "mod")]
    upsert_relations(rel, db_path=db)
    upsert_relations(rel, db_path=db)  # duplicate — should be ignored

    result = get_relations("/x.rs", db_path=db)
    assert len(result) == 1


def test_get_graph_single_node(tmp_path):
    db = _make_db(tmp_path)
    result = get_graph("/isolated.py", depth=1, db_path=db)
    assert result["nodes"] == ["/isolated.py"]
    assert result["edges"] == []


def test_get_graph_depth_bfs(tmp_path):
    db = _make_db(tmp_path)
    # a → b → c chain
    upsert_relations([
        ("/a.py", "/b.py", "imports"),
        ("/b.py", "/c.py", "imports"),
    ], db_path=db)

    # depth=1: only a + b
    g1 = get_graph("/a.py", depth=1, db_path=db)
    assert "/a.py" in g1["nodes"]
    assert "/b.py" in g1["nodes"]
    assert "/c.py" not in g1["nodes"]

    # depth=2: all three
    g2 = get_graph("/a.py", depth=2, db_path=db)
    assert "/c.py" in g2["nodes"]


def test_get_relations_target(tmp_path):
    """get_relations also returns edges where path is the *target*."""
    db = _make_db(tmp_path)
    upsert_relations([("/x.py", "/y.py", "imports")], db_path=db)

    result = get_relations("/y.py", db_path=db)
    assert len(result) == 1
    assert result[0]["from"] == "/x.py"
    assert result[0]["to"]   == "/y.py"


# ── Rust paths ────────────────────────────────────────────────────────────────


def _rust_workspace(tmp_path: Path) -> Path:
    """Workspace with crates `core-lib` (graph, sources/{mod, git}) and `cli`."""
    (tmp_path / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/*"]\n')
    core = tmp_path / "crates" / "core-lib"
    (core / "src" / "sources").mkdir(parents=True)
    (core / "Cargo.toml").write_text('[package]\nname = "core-lib"\nversion = "0.1.0"\n')
    (core / "src" / "lib.rs").write_text("pub mod graph;\npub(crate) mod sources;\n")
    (core / "src" / "graph.rs").write_text("pub struct Graph;\n")
    (core / "src" / "sources.rs").write_text("pub mod git;\n")
    (core / "src" / "sources" / "git.rs").write_text("use super::super::graph::Graph;\n")
    cli = tmp_path / "crates" / "cli"
    (cli / "src").mkdir(parents=True)
    (cli / "tests").mkdir()
    (cli / "Cargo.toml").write_text('[package]\nname = "cli"\nversion = "0.1.0"\n')
    return tmp_path


def _targets(path: Path, kind: str) -> set[str]:
    return {Path(t).name for _, t, k in extract_relations(str(path)) if k == kind}


def test_extract_rs_pub_mod_and_nested_module_dir(tmp_path):
    ws = _rust_workspace(tmp_path)
    src = ws / "crates" / "core-lib" / "src"
    assert _targets(src / "lib.rs", "mod") == {"graph.rs", "sources.rs"}
    # `mod git;` in sources.rs lives in sources/git.rs (2018 layout).
    assert _targets(src / "sources.rs", "mod") == {"git.rs"}


def test_extract_rs_use_and_qualified_paths(tmp_path):
    ws = _rust_workspace(tmp_path)
    src = ws / "crates" / "core-lib" / "src"
    assert _targets(src / "sources" / "git.rs", "imports") == {"graph.rs"}

    main = ws / "crates" / "cli" / "src" / "main.rs"
    main.write_text(
        "use core_lib::{graph::{self, Graph as G}, sources::git};\n"
        "use std::io;\n"
        "fn f() { let _ = core_lib::graph::Graph; crate::nothing::x(); }\n"
    )
    assert _targets(main, "imports") == {"graph.rs", "git.rs"}


def test_extract_rs_crate_paths_outside_src_do_not_resolve(tmp_path):
    ws = _rust_workspace(tmp_path)
    core = ws / "crates" / "core-lib"
    (core / "tests").mkdir()
    test = core / "tests" / "graph_tests.rs"
    # `crate::` in an integration test is the test crate itself, not the library.
    test.write_text("use crate::graph::Graph;\nuse core_lib::sources;\n")
    assert _targets(test, "imports") == {"sources.rs"}


def test_extract_rs_crate_root_only_paths_are_not_linked(tmp_path):
    ws = _rust_workspace(tmp_path)
    src = ws / "crates" / "core-lib" / "src"
    (src / "graph.rs").write_text("use crate::Thing;\nuse self::Inner;\n")
    assert _targets(src / "graph.rs", "imports") == set()


def test_extract_rs_crate_roots_outside_src_keep_children_beside_them(tmp_path):
    ws = _rust_workspace(tmp_path)
    cli = ws / "crates" / "cli"
    (cli / "tests" / "common").mkdir()
    (cli / "tests" / "common" / "mod.rs").write_text("pub fn setup() {}\n")
    test = cli / "tests" / "integration.rs"
    test.write_text("mod common;\n")
    assert _targets(test, "mod") == {"mod.rs"}
    (cli / "build_helpers.rs").write_text("")
    build = cli / "build.rs"
    build.write_text("mod build_helpers;\n")
    assert _targets(build, "mod") == {"build_helpers.rs"}


def test_extract_rs_inline_test_modules_do_not_link_to_the_parent(tmp_path):
    ws = _rust_workspace(tmp_path)
    git = ws / "crates" / "core-lib" / "src" / "sources" / "git.rs"
    git.write_text(
        "pub fn f() {}\n"
        "#[cfg(test)]\n"
        "mod tests {\n"
        "    use super::*;\n"
        "    use super::super::graph;\n"  # inside `tests`, this is `sources`
        "    use crate::graph::Graph;\n"
        "}\n"
    )
    assert _targets(git, "imports") == {"graph.rs"}  # from crate::, not super


def test_extract_rs_ignores_comments_and_strings(tmp_path):
    ws = _rust_workspace(tmp_path)
    main = ws / "crates" / "cli" / "src" / "main.rs"
    main.write_text(
        "use core_lib::{\n"
        "    graph, // the graph; see core_lib::sources\n"
        "    sources::git,\n"
        "};\n"
        'fn f() { log("core_lib::sources is unrelated"); let q = \'"\'; }\n'
        "/* core_lib::sources */\n"
    )
    assert _targets(main, "imports") == {"graph.rs", "git.rs"}


def test_extract_rs_lib_name_and_repo_boundary(tmp_path):
    (tmp_path / "repo").mkdir()
    ws = _rust_workspace(tmp_path / "repo")
    (ws / ".git").mkdir()
    core = ws / "crates" / "core-lib"
    (core / "Cargo.toml").write_text(
        '[package]\nname = "core-lib"\nversion = "0.1.0"\n\n[lib]\nname = "corelib"\n'
    )
    # A workspace manifest above the repository must not be used.
    (tmp_path / "Cargo.toml").write_text('[workspace]\nmembers = ["*/*"]\n')
    (tmp_path / "other" / "src").mkdir(parents=True)
    (tmp_path / "other" / "Cargo.toml").write_text('[package]\nname = "other"\n')
    (tmp_path / "other" / "src" / "x.rs").write_text("")
    main = ws / "crates" / "cli" / "src" / "main.rs"
    main.write_text("use corelib::graph;\nuse other::x;\n")
    from ai.relations import extract

    extract._workspace_crates_cached.cache_clear()
    assert _targets(main, "imports") == {"graph.rs"}
