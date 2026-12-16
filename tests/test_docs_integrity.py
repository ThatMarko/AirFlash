import hashlib
import json
import re
import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
LINK_RE = re.compile(r'(?<!!)\[[^\]]*\]\(([^)]+)\)')


def _lf_sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes().replace(b"\r\n", b"\n")).hexdigest()


def test_tracked_markdown_relative_links_resolve():
    files = subprocess.run(
        ["git", "ls-files", "*.md"],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.splitlines()
    broken = []
    for name in files:
        source = ROOT / name
        text = source.read_text(encoding="utf-8")
        for match in LINK_RE.finditer(text):
            target = match.group(1).strip()
            if target.startswith(("http://", "https://", "#", "mailto:")):
                continue
            target = target.split("#", 1)[0]
            if not target:
                continue
            resolved = (source.parent / target).resolve()
            if not resolved.exists():
                line = text[: match.start()].count("\n") + 1
                broken.append(f"{name}:{line}: missing {target}")
    assert not broken, "\n".join(broken)


def test_upstream_draft_manifest_hashes_match():
    manifest_path = ROOT / "docs/issues/upstream-drafts/manifest.json"
    if not manifest_path.exists():
        pytest.skip("fork-only planning manifest")
    root = manifest_path.parent
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    for record in manifest.get("records", []):
        if record.get("draft") and record.get("sha256"):
            digest = _lf_sha256(root / record["draft"])
            assert digest == record["sha256"], record["draft"]
    consolidated = manifest["publication_reconciliation_2026_10_20"][
        "consolidated_draft_sha256_lf"
    ]
    for key, name in (
        ("issue", "reliability-current-issue.md"),
        ("pr", "reliability-current-pr.md"),
    ):
        digest = _lf_sha256(root / name)
        assert digest == consolidated[key], name


def test_manifest_hash_normalizes_crlf_newlines(tmp_path):
    content = b"# Draft\n\nLine one\nLine two\n"
    lf = tmp_path / "lf.md"
    crlf = tmp_path / "crlf.md"
    lf.write_bytes(content)
    crlf.write_bytes(content.replace(b"\n", b"\r\n"))
    expected = hashlib.sha256(content).hexdigest()
    assert _lf_sha256(lf) == expected
    assert _lf_sha256(crlf) == expected
