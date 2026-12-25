#!/usr/bin/env python3
"""Sync terminal/MCP source modules from filegram/filegram-desktop.

Upstream (filegram-desktop) is the single source of truth for these files.
Most files are copied byte-identically; only the iced theme `Mode` import in
`settings.rs` and `mcp.rs` is rewritten to a local iced-free enum, and the
replacement count is asserted so upstream refactors fail loudly instead of
silently diverging.

Usage:
  python3 scripts/sync-from-desktop.py --desktop-dir ../filegram-desktop --sha <sha>
  python3 scripts/sync-from-desktop.py --ref master          # sync latest branch
  python3 scripts/sync-from-desktop.py --check               # verify against .desktop-rev
"""

from __future__ import annotations

import argparse
import io
import re
import subprocess
import sys
import tarfile
import urllib.request
from pathlib import Path

DESKTOP_REPO = "filegram/filegram-desktop"
REPO_ROOT = Path(__file__).resolve().parent.parent
PIN_FILE = REPO_ROOT / ".desktop-rev"

BYTE_IDENTICAL_FILES = [
    "src/disk.rs",
    "src/format.rs",
    "src/fs_tree.rs",
    "src/treemap.rs",
    "src/scanner.rs",
    "src/i18n.rs",
    "src/cli/mod.rs",
    "src/cli/report.rs",
    "src/cli/bricks.rs",
    "src/cli/tui.rs",
]

# path -> [(old_line, new_line, expected_occurrences)]
PATCHED_FILES = {
    "src/settings.rs": [
        ("use iced::theme::Mode;", "use crate::settings_mode::Mode;", 1),
    ],
    "src/mcp.rs": [
        ("use iced::theme::Mode;", "use crate::settings_mode::Mode;", 1),
    ],
}

ALL_SYNCED = sorted(BYTE_IDENTICAL_FILES + sorted(PATCHED_FILES))


def resolve_ref(ref: str) -> str:
    out = subprocess.check_output(
        [
            "git",
            "ls-remote",
            f"https://github.com/{DESKTOP_REPO}.git",
            f"refs/heads/{ref}",
        ],
        text=True,
    ).strip()
    if not out:
        raise SystemExit(f"error: cannot resolve branch '{ref}' on {DESKTOP_REPO}")
    return out.split()[0]


def read_from_local(desktop_dir: Path, sha: str) -> dict[str, bytes]:
    files = {}
    for rel in ALL_SYNCED:
        files[rel] = subprocess.check_output(
            ["git", "-C", str(desktop_dir), "show", f"{sha}:{rel}"]
        )
    return files


def read_from_tarball(sha: str) -> dict[str, bytes]:
    url = f"https://codeload.github.com/{DESKTOP_REPO}/tar.gz/{sha}"
    with urllib.request.urlopen(url, timeout=60) as resp:
        blob = resp.read()
    files = {}
    with tarfile.open(fileobj=io.BytesIO(blob), mode="r:gz") as tf:
        members = {m.name.split("/", 1)[1]: m for m in tf.getmembers() if "/" in m.name}
        for rel in ALL_SYNCED:
            member = members.get(rel)
            if member is None:
                raise SystemExit(f"error: {rel} missing in upstream archive at {sha}")
            extracted = tf.extractfile(member)
            assert extracted is not None
            files[rel] = extracted.read()
    return files


def apply_transforms(raw: dict[str, bytes]) -> dict[str, bytes]:
    result = dict(raw)
    for rel, rules in PATCHED_FILES.items():
        text = result[rel].decode("utf-8")
        for old, new, expected in rules:
            found = text.count(old)
            if found != expected:
                raise SystemExit(
                    f"error: transform rule for {rel} expected {expected} occurrence(s) of {old!r}, "
                    f"found {found} — update sync-from-desktop.py deliberately, do not edit by hand"
                )
            text = text.replace(old, new)
        result[rel] = text.encode("utf-8")
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--desktop-dir", type=Path, help="local filegram-desktop checkout")
    parser.add_argument("--ref", help="upstream branch name (default: master when syncing)")
    parser.add_argument("--sha", help="exact upstream commit SHA")
    parser.add_argument(
        "--check",
        action="store_true",
        help="verify working tree matches pinned upstream commit without modifying files",
    )
    args = parser.parse_args()

    if args.check:
        if args.sha:
            sha = args.sha
        elif PIN_FILE.exists():
            sha = PIN_FILE.read_text(encoding="utf-8").strip()
        else:
            raise SystemExit("error: --check needs .desktop-rev pin file or --sha")
        if not re.fullmatch(r"[0-9a-f]{40}", sha):
            raise SystemExit(f"error: invalid pinned SHA {sha!r}")
    elif args.sha:
        sha = args.sha
    elif args.ref:
        sha = resolve_ref(args.ref)
    else:
        sha = resolve_ref("master")

    if args.desktop_dir:
        sha_out = subprocess.check_output(
            ["git", "-C", str(args.desktop_dir), "rev-parse", sha], text=True
        ).strip()
        sha = sha_out
        expected = apply_transforms(read_from_local(args.desktop_dir, sha))
    else:
        expected = apply_transforms(read_from_tarball(sha))

    if args.check:
        mismatches = []
        for rel, content in expected.items():
            local = REPO_ROOT / rel
            if not local.exists() or local.read_bytes() != content:
                mismatches.append(rel)
        if mismatches:
            print(
                "error: synced files differ from filegram-desktop at "
                f"{sha}:\n  " + "\n  ".join(mismatches),
                file=sys.stderr,
            )
            print(
                "Edit the canonical file in filegram/filegram-desktop, or run "
                "`python3 scripts/sync-from-desktop.py --ref master` to sync.",
                file=sys.stderr,
            )
            return 1
        print(f"OK: {len(ALL_SYNCED)} synced files match filegram-desktop@{sha[:12]}")
        return 0

    for rel, content in expected.items():
        dest = REPO_ROOT / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(content)
    PIN_FILE.write_text(sha + "\n", encoding="utf-8")
    print(f"Synced {len(ALL_SYNCED)} files from {DESKTOP_REPO}@{sha} into {REPO_ROOT}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
