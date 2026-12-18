"""
Extract explicit import/reference relationships from source files.

Supports: Python (.py), Rust (.rs), TypeScript/JavaScript (.ts/.tsx/.js/.jsx).
Returns (from_path, to_path, kind) triples — only where to_path exists on disk.
Never raises; returns [] on any failure.
"""

import functools
import logging
import re
import time
from pathlib import Path

logger = logging.getLogger(__name__)

# Bump when extraction finds new kinds of edges: the indexer then re-extracts
# relations for every file once, not just for files that changed.
RELATIONS_VERSION = 2

# ── public API ────────────────────────────────────────────────────────────────


def extract_relations(path: str) -> list[tuple[str, str, str]]:
    """
    Return explicit file-level relations originating from `path`.
    Each relation is (from_path, to_path, kind).
    """
    try:
        p = Path(path)
        content = p.read_text(encoding="utf-8", errors="replace")
        base_dir = p.parent
        ext = p.suffix.lower()

        if ext == ".py":
            return _extract_python(path, content, base_dir)
        elif ext == ".rs":
            return _extract_rust(path, content, base_dir)
        elif ext in {".ts", ".tsx", ".js", ".jsx"}:
            return _extract_ts(path, content, base_dir)
        return []
    except Exception as e:
        logger.debug("extract_relations failed for %s: %s", path, e)
        return []


# ── extractors ────────────────────────────────────────────────────────────────

# `from .foo.bar import x` or `from ..foo import x`
_PY_REL_IMPORT = re.compile(
    r"^\s*from\s+(\.+)([\w.]*)\s+import\s+([\w,\s*]+)",
    re.MULTILINE,
)
# `from foo.bar import x` (absolute)
_PY_ABS_FROM = re.compile(
    r"^\s*from\s+([A-Za-z][\w.]*)\s+import",
    re.MULTILINE,
)
# `import foo.bar`
_PY_IMPORT = re.compile(
    r"^\s*import\s+([A-Za-z][\w.]*)",
    re.MULTILINE,
)


def _extract_python(from_path: str, content: str, base_dir: Path) -> list[tuple[str, str, str]]:
    rels = []

    # 1. Relative imports: `from . import utils` / `from ..common import foo`
    for m in _PY_REL_IMPORT.finditer(content):
        dots = m.group(1)  # "." or ".."
        module = m.group(2).strip()  # module after dots (may be empty)
        names = [n.strip() for n in m.group(3).split(",") if n.strip() and n.strip() != "*"]

        level = len(dots)
        anchor = base_dir
        for _ in range(level - 1):
            anchor = anchor.parent

        if module:
            # `from ..common import foo` → resolve common package, then look for foo inside
            pkg = _resolve_python_module(module, anchor)
            if pkg:
                rels.append((from_path, str(pkg), "imports"))
            # Also try resolving individual names as submodules of module
            pkg_dir = anchor
            for part in module.split("."):
                pkg_dir = pkg_dir / part
            for name in names:
                sub = _resolve_python_module(name, pkg_dir)
                if sub and str(sub) != str(pkg):
                    rels.append((from_path, str(sub), "imports"))
        else:
            # `from . import utils, helpers` → check each name in anchor dir
            for name in names:
                candidate = _resolve_python_module(name, anchor)
                if candidate:
                    rels.append((from_path, str(candidate), "imports"))

    # 2. Absolute from-imports: `from ai.embeddings.store import search`
    for m in _PY_ABS_FROM.finditer(content):
        candidate = _resolve_python_module(m.group(1), base_dir)
        if candidate:
            rels.append((from_path, str(candidate), "imports"))

    # 3. Bare imports: `import os.path` (only resolve if file exists)
    for m in _PY_IMPORT.finditer(content):
        candidate = _resolve_python_module(m.group(1), base_dir)
        if candidate:
            rels.append((from_path, str(candidate), "imports"))

    # Deduplicate
    seen: set[tuple[str, str, str]] = set()
    unique = []
    for r in rels:
        if r not in seen:
            seen.add(r)
            unique.append(r)
    return unique


def _resolve_python_module(module: str, base_dir: Path) -> Path | None:
    """Walk up from base_dir looking for a matching .py file or package."""
    if not module:
        return None
    parts = module.split(".")
    # Search from base_dir upward (up to 5 levels) to find a project root
    search_roots = [base_dir]
    cur = base_dir
    for _ in range(5):
        cur = cur.parent
        search_roots.append(cur)

    for root in search_roots:
        # e.g. ai.embeddings.store → ai/embeddings/store.py
        candidate = root.joinpath(*parts).with_suffix(".py")
        if candidate.exists():
            return candidate.resolve()
        # package init: ai/embeddings/__init__.py
        pkg = root.joinpath(*parts, "__init__.py")
        if pkg.exists():
            return pkg.resolve()
    return None


# `mod foo;`, `pub mod foo;`, `pub(crate) mod foo;` (not inline `mod foo { … }`)
_RS_MOD = re.compile(r"^[ \t]*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;", re.MULTILINE)
# Start of an inline module body: `mod tests {`
_RS_INLINE_MOD = re.compile(r"\bmod\s+\w+\s*\{")
# `use a::b::{c, d};` and `pub use …;` (the tree is expanded by _expand_use_tree)
_RS_USE = re.compile(r"^[ \t]*(?:pub(?:\([^)]*\))?\s+)?use\s+([^;]+);", re.MULTILINE)
# Qualified paths in code: `crate::graph::open()`, `organon_core::git::x`
_RS_PATH = re.compile(r"(?<![\w:])([A-Za-z_]\w*(?:::[A-Za-z_]\w*)+)")
_RS_ROOT_FILES = {"lib.rs", "main.rs", "mod.rs"}
_CARGO_NAME = re.compile(r"^\s*name\s*=\s*\"([^\"]+)\"", re.MULTILINE)
# Workspace crate maps are re-read at most this often (seconds), so a crate
# added while the indexer runs is picked up.
_CRATES_TTL = 60


def _extract_rust(from_path: str, content: str, base_dir: Path) -> list[tuple[str, str, str]]:
    """`mod` edges to child modules and `imports` edges to modules named in paths.

    Paths come from `use` trees and from qualified paths in code (`crate::x::f()`),
    after comments and string literals are blanked out. `crate::`, `self::` and
    `super::` resolve within the file's own crate; `other_crate::` resolves
    when that crate is a member of the same Cargo workspace. Each path links
    to its deepest segment that is a module file; paths that only name the
    crate root (`lib.rs`/`main.rs`) are not linked. Inside inline modules
    (`mod tests { … }`) `self`/`super` and `mod x;` mean something else, so
    they are skipped there.
    """
    file = Path(from_path)
    me = file.resolve()
    code = _blank_comments_and_strings(content)
    inline = _inline_module_spans(code)

    def in_inline(pos: int) -> bool:
        return any(start <= pos < end for start, end in inline)

    crate = _rust_crate_of(file)
    rels: list[tuple[str, str, str]] = []
    mod_dir = _rust_child_dir(file, crate)
    for m in _RS_MOD.finditer(code):
        if in_inline(m.start()):
            continue
        name = m.group(1)
        for candidate in (mod_dir / f"{name}.rs", mod_dir / name / "mod.rs"):
            if candidate.exists():
                rels.append((from_path, str(candidate.resolve()), "mod"))
                break

    if crate is None:
        return rels
    src, module, crates = crate

    paths: list[list[str]] = []
    for m in _RS_USE.finditer(code):
        local = in_inline(m.start())
        paths.extend(
            p for p in _expand_use_tree(m.group(1)) if not (local and p[0] in ("self", "super"))
        )
    for m in _RS_PATH.finditer(code):
        segments = m.group(1).split("::")
        if not (segments[0] in ("self", "super") and in_inline(m.start())):
            paths.append(segments)

    seen: set[Path] = set()
    resolved: dict[tuple[str, ...], Path | None] = {}
    for segments in paths:
        key = tuple(segments)
        if key not in resolved:
            resolved[key] = _resolve_rust_path(segments, src, module, crates)
        target = resolved[key]
        if target is not None and target != me and target not in seen:
            seen.add(target)
            rels.append((from_path, str(target), "imports"))
    return rels


# Comments and literals to blank. Raw strings need their own closing
# delimiter and block comments nest, so those two are finished by hand.
_RS_TOKEN = re.compile(
    r"""//[^\n]*"""  # line comment
    r"""|/\*"""  # block comment start
    r"""|(?<![\w])r(#*)\""""  # raw string start: r"  r#"
    r"""|"(?:\\.|[^"\\])*"?"""  # string, escapes allowed, maybe unterminated
    r"""|'(?:\\.[^']*|[^'\\])'"""  # char literal ('x', '\n'); not a lifetime
)


def _blank_comments_and_strings(code: str) -> str:
    """Replace comments and string/char literals with spaces.

    Newlines and length are kept, so match positions and `^` anchors still
    hold. Handles nested block comments, escapes, raw strings (`r#"…"#`) and
    tells char literals (`'"'`) from lifetimes (`'a`).
    """
    out = list(code)
    n = len(code)
    pos = 0
    while (m := _RS_TOKEN.search(code, pos)) is not None:
        start, end = m.start(), m.end()
        token = m.group(0)
        if token == "/*":
            depth, end = 1, start + 2
            while end < n and depth:
                if code.startswith("/*", end):
                    depth, end = depth + 1, end + 2
                elif code.startswith("*/", end):
                    depth, end = depth - 1, end + 2
                else:
                    end += 1
        elif m.group(1) is not None:
            close = code.find('"' + m.group(1), end)
            end = n if close == -1 else close + 1 + len(m.group(1))
        for k in range(start, end):
            if out[k] != "\n":
                out[k] = " "
        pos = max(end, start + 1)
    return "".join(out)


def _inline_module_spans(code: str) -> list[tuple[int, int]]:
    """(start, end) offsets of inline `mod x { … }` bodies in blanked code."""
    spans = []
    for m in _RS_INLINE_MOD.finditer(code):
        depth, j = 1, m.end()
        while j < len(code) and depth:
            depth += code[j] == "{"
            depth -= code[j] == "}"
            j += 1
        spans.append((m.end(), j))
    return spans


def _rust_child_dir(
    file: Path, crate: tuple[Path, list[str] | None, dict[str, Path]] | None
) -> Path:
    """Directory holding the child modules declared with `mod x;` in `file`.

    Crate roots (lib.rs, main.rs, a binary, test, example or build script)
    and mod.rs keep children beside them; another module file `foo.rs` keeps
    them in `foo/`.
    """
    is_module_file = crate is not None and crate[1] is not None and file.name not in _RS_ROOT_FILES
    return file.parent / file.stem if is_module_file else file.parent


def _rust_crate_of(file: Path) -> tuple[Path, list[str] | None, dict[str, Path]] | None:
    """(src dir, module path of `file`, workspace crate name → src dir).

    Files outside the library module tree (tests, benches, build scripts,
    binaries under `src/bin/`) are their own crate roots: their module path is
    None, so only workspace crate names resolve for them.
    """
    manifest_dir = next((d for d in file.resolve().parents if (d / "Cargo.toml").is_file()), None)
    if manifest_dir is None:
        return None
    src = manifest_dir / "src"
    crates = _workspace_crates(manifest_dir)
    try:
        parts = list(file.resolve().relative_to(src).parts)
    except ValueError:
        return src, None, crates
    if parts[0] == "bin":
        return src, None, crates
    if parts[-1] in _RS_ROOT_FILES:
        parts = parts[:-1]
    else:
        parts[-1] = Path(parts[-1]).stem
    return src, parts, crates


def _workspace_crates(manifest_dir: Path) -> dict[str, Path]:
    """Crate name (as used in paths) → src dir, for the workspace around `manifest_dir`."""
    return dict(_workspace_crates_cached(str(manifest_dir), int(time.monotonic() // _CRATES_TTL)))


@functools.lru_cache(maxsize=64)
def _workspace_crates_cached(manifest_dir: str, _bucket: int) -> tuple[tuple[str, Path], ...]:
    """The workspace root is the nearest ancestor manifest with `[workspace]`,
    not above the repository root (a `.git` directory or file): a stray
    `~/Cargo.toml` must not pull in unrelated crates."""
    start = Path(manifest_dir)
    root = start
    for d in [start, *start.parents]:
        manifest = d / "Cargo.toml"
        if manifest.is_file() and "[workspace]" in _read(manifest):
            root = d
            break
        if (d / ".git").exists():
            break
    found = []
    for manifest in [root / "Cargo.toml", *root.glob("*/Cargo.toml"), *root.glob("*/*/Cargo.toml")]:
        text = _read(manifest)
        for section in ("[package]", "[lib]"):
            body = text.split(section, 1)
            if len(body) == 2:
                # Only up to the next table header.
                m = _CARGO_NAME.search(body[1].split("\n[", 1)[0])
                if m:
                    found.append((m.group(1).replace("-", "_"), manifest.parent / "src"))
    return tuple(found)


def _read(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""


def _expand_use_tree(tree: str) -> list[list[str]]:
    """`a::{b, c::{d as e, *}}` → [[a, b], [a, c, d], [a, c]] (aliases and globs dropped)."""
    tree = re.sub(r"\s+as\s+\w+", "", tree)  # aliases name the same module
    tree = re.sub(r"\s+", "", tree).removeprefix("::")
    out: list[list[str]] = []

    def walk(prefix: list[str], node: str) -> None:
        brace = node.find("{")
        if brace == -1:
            # `self` inside braces names the prefix module itself.
            segs = [s for s in node.split("::") if s and s != "*" and not (prefix and s == "self")]
            if prefix or segs:
                out.append(prefix + segs)
            return
        head = [s for s in node[:brace].split("::") if s]
        inner = node[brace + 1 : node.rfind("}")]
        for part in _split_top_level(inner):
            walk(prefix + head, part)

    walk([], tree)
    return out


def _split_top_level(inner: str) -> list[str]:
    parts, depth, cur = [], 0, []
    for ch in inner:
        if ch == "," and depth == 0:
            parts.append("".join(cur))
            cur = []
            continue
        depth += ch == "{"
        depth -= ch == "}"
        cur.append(ch)
    parts.append("".join(cur))
    return [p for p in parts if p]


def _resolve_rust_path(
    segments: list[str], src: Path, module: list[str] | None, crates: dict[str, Path]
) -> Path | None:
    """The deepest module file named by a path, or None."""
    if not segments:
        return None
    first, rest = segments[0], segments[1:]
    if first in ("crate", "self", "super") and module is None:
        return None
    if first == "crate":
        root, base = src, []
    elif first == "self":
        root, base = src, list(module)
    elif first == "super":
        base = list(module)
        while rest and rest[0] == "super":
            rest = rest[1:]
            base = base[:-1]
        root, base = src, base[:-1]
    elif first in crates:
        root, base = crates[first], []
    else:
        return None
    full = base + rest
    for n in range(len(full), 0, -1):
        for candidate in (
            root.joinpath(*full[:n]).with_suffix(".rs"),
            root.joinpath(*full[:n], "mod.rs"),
        ):
            if candidate.is_file():
                return candidate.resolve()
    return None


_TS_IMPORT = re.compile(
    r"""(?:import|export)\s+.*?from\s+['"]([^'"]+)['"]""",
    re.MULTILINE,
)
_TS_REQUIRE = re.compile(r"""require\s*\(\s*['"]([^'"]+)['"]\s*\)""")

_TS_EXTENSIONS = [".ts", ".tsx", ".js", ".jsx", "/index.ts", "/index.tsx", "/index.js"]


def _extract_ts(from_path: str, content: str, base_dir: Path) -> list[tuple[str, str, str]]:
    rels = []
    specifiers: list[str] = []
    for m in _TS_IMPORT.finditer(content):
        specifiers.append(m.group(1))
    for m in _TS_REQUIRE.finditer(content):
        specifiers.append(m.group(1))

    for spec in specifiers:
        if not spec.startswith("."):
            continue  # skip node_modules
        resolved = _resolve_ts(spec, base_dir)
        if resolved:
            rels.append((from_path, str(resolved), "imports"))
    return rels


def _resolve_ts(spec: str, base_dir: Path) -> Path | None:
    base = (base_dir / spec).resolve()
    # Try exact path first
    if base.exists() and base.is_file():
        return base
    # Try with extensions
    for ext in _TS_EXTENSIONS:
        candidate = Path(str(base) + ext) if not ext.startswith("/") else base / ext.lstrip("/")
        if candidate.exists():
            return candidate
    return None
