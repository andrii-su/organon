"""Content extraction from files."""

import logging
import mimetypes
from pathlib import Path

from ai.common.sensitive import is_sensitive

logger = logging.getLogger(__name__)

# Code extensions treated as plain text
CODE_EXTENSIONS = {
    ".py",
    ".rs",
    ".ts",
    ".tsx",
    ".js",
    ".jsx",
    ".go",
    ".java",
    ".c",
    ".cpp",
    ".h",
    ".hpp",
    ".cs",
    ".rb",
    ".php",
    ".swift",
    ".kt",
    ".sh",
    ".bash",
    ".zsh",
    ".fish",
    ".toml",
    ".yaml",
    ".yml",
    ".json",
    ".xml",
    ".sql",
    ".graphql",
    ".md",
    ".rst",
    ".txt",
    ".css",
    ".scss",
    ".html",
    ".dockerfile",
    ".makefile",
}

# Default extraction length (bridge `extract_text`, the "has text" check).
# Embeddings take more of a file, in chunks: see ai/embeddings/store.py.
MAX_CHARS = 32_000
# Full-text search indexes up to this much of each file, so identifiers deep in
# a large source file are still found. Same limit as history snapshots.
FTS_MAX_CHARS = 256 * 1024


def extract_text(path: str, max_chars: int = MAX_CHARS) -> str | None:
    """Extract text content from a file, at most ``max_chars`` characters.
    Returns None if not extractable.

    Sensitive files (secrets, keys) are never read; see ai.common.sensitive.
    """
    if is_sensitive(path):
        logger.debug("sensitive file detected, not extracted")
        return None
    p = Path(path)
    if not p.exists() or not p.is_file():
        logger.debug("not found or not a file: %s", path)
        return None

    suffix = p.suffix.lower()

    if suffix in CODE_EXTENSIONS:
        logger.debug("code file [%s]: %s", suffix, path)
        return _read_text(p, max_chars)

    mime, _ = mimetypes.guess_type(path)
    if mime and mime.startswith("text/"):
        logger.debug("text MIME [%s]: %s", mime, path)
        return _read_text(p, max_chars)

    if suffix == ".pdf":
        logger.debug("PDF: %s", path)
        return _extract_pdf(path, max_chars)

    # Fallback: try UTF-8 read for small extensionless files (Dockerfile, Makefile, etc.)
    if p.stat().st_size < 1_000_000:
        try:
            content = p.read_text(errors="strict", encoding="utf-8")
            logger.debug("utf-8 fallback: %s", path)
            return content[:max_chars]
        except (UnicodeDecodeError, PermissionError):
            logger.debug("binary or permission error: %s", path)

    logger.debug("not extractable: %s", path)
    return None


def _read_text(p: Path, max_chars: int) -> str | None:
    try:
        content = p.read_text(errors="ignore")
        if len(content) > max_chars:
            logger.debug("truncated %d→%d chars: %s", len(content), max_chars, p)
        return content[:max_chars]
    except (PermissionError, OSError) as e:
        logger.warning("read error for %s: %s", p, e)
        return None


def _extract_pdf(path: str, max_chars: int) -> str | None:
    try:
        import pypdf

        reader = pypdf.PdfReader(path)
        text = "\n".join(page.extract_text() or "" for page in reader.pages)
        logger.debug("PDF extracted %d chars: %s", len(text), path)
        return text[:max_chars]
    except ImportError:
        logger.warning("pypdf not installed, cannot extract PDF: %s", path)
        return None
    except Exception as e:
        logger.warning("PDF extraction failed for %s: %s", path, e)
        return None
