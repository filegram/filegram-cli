#!/usr/bin/env bash
# Builds a cross-platform MCPB bundle for standalone `filegram-cli --mcp` from
# available release assets and writes the matching MCP Registry `server.json`.
# Linux and Windows binaries are required; macOS binary is included automatically
# when its release asset has already been uploaded, and compatibility.platforms
# reflects exactly what is bundled.
# Usage: scripts/package-mcpb.sh <version> [out_dir] [server_json_path]
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
version="${1:-${VERSION:-}}"
version="${version#v}"
out_dir="${2:-$repo_root/dist}"
server_json="${3:-$repo_root/server.json}"

[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "error: version must be X.Y.Z, got '$version'" >&2; exit 1; }

base_url="https://github.com/filegram/filegram-cli/releases/download/v${version}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
stage="$work/bundle"
mkdir -p "$stage/server" "$out_dir"

echo "Downloading filegram-cli v$version binaries from GitHub Releases..."
curl -fsSL "$base_url/filegram-cli-linux-x86_64" -o "$stage/server/filegram-cli-linux-x86_64"
curl -fsSL "$base_url/filegram-cli-windows-x86_64.exe" -o "$stage/server/filegram-cli-windows-x86_64.exe"
if ! curl -fsSL "$base_url/filegram-cli-macos-x86_64" -o "$stage/server/filegram-cli-macos"; then
    rm -f "$stage/server/filegram-cli-macos"
    echo "macOS binary not in release yet — bundling available platforms (linux, win32)."
fi
chmod 755 "$stage"/server/*
cp "$repo_root/assets/icon.png" "$stage/icon.png"

PKG_VERSION="$version" python3 - "$stage/manifest.json" "$stage" <<'PY'
import json, os, sys

manifest_path, stage = sys.argv[1], sys.argv[2]
has_mac = os.path.exists(os.path.join(stage, "server/filegram-cli-macos"))
overrides = {
    "linux": {"command": "server/filegram-cli-linux-x86_64", "args": ["--mcp"]},
    "win32": {"command": "server/filegram-cli-windows-x86_64.exe", "args": ["--mcp"]},
}
platforms = ["linux", "win32"]
if has_mac:
    overrides["darwin"] = {"command": "server/filegram-cli-macos", "args": ["--mcp"]}
    platforms.append("darwin")

manifest = {
    "manifest_version": "0.3",
    "name": "filegram-cli",
    "display_name": "Filegram CLI",
    "version": os.environ["PKG_VERSION"],
    "description": "Lightweight disk space analyzer for terminals: MCP tools for fast scans, treemap bricks and large files.",
    "long_description": (
        "Standalone terminal-only build of Filegram (no GUI toolkit dependencies) with a built-in MCP server "
        "(`filegram-cli --mcp`) exposing **8 tools** (`scan`, `rescan`, `bricks`, `largest_files`, `disks`, `open`, "
        "`trash`, `settings`). Runs locally, parallel directory scanner, cached-tree browsing without rescanning, "
        "no telemetry or update checks in MCP mode. Bundled platforms: " + ", ".join(platforms) + "."
    ),
    "author": {"name": "Filegram", "url": "https://github.com/filegram"},
    "icon": "icon.png",
    "license": "MIT",
    "repository": {"type": "git", "url": "https://github.com/filegram/filegram-cli"},
    "homepage": "https://github.com/filegram/filegram-cli",
    "documentation": "https://github.com/filegram/filegram-cli#mcp-server-filegram-cli---mcp",
    "support": "https://github.com/filegram/filegram-cli/issues",
    "privacy_policies": ["https://github.com/filegram/filegram-desktop/blob/master/PRIVACY.md"],
    "keywords": ["cli", "disk-space", "disk-usage", "treemap", "filesystem", "storage", "analyzer", "rust"],
    "tools": [
        {"name": "scan", "description": "Fast parallel disk scan of a directory; caches tree and returns summary and child bricks."},
        {"name": "rescan", "description": "Rescan the current cached root (or a new path) and refresh the cached tree."},
        {"name": "bricks", "description": "List child bricks of a cached scan node without rescanning, with pagination and optional treemap rectangles."},
        {"name": "largest_files", "description": "List the largest individual files in the cached scan tree or a subtree."},
        {"name": "disks", "description": "List mounted volumes and their total, used and free capacity."},
        {"name": "open", "description": "Open or reveal a file/folder in the OS file manager (supports dry_run)."},
        {"name": "trash", "description": "Move an item to the OS trash with confirmation preview and cached-tree update."},
        {"name": "settings", "description": "Read or update Filegram theme and language settings."},
    ],
    "server": {
        "type": "binary",
        "entry_point": "server/filegram-cli-linux-x86_64",
        "mcp_config": {
            "command": "server/filegram-cli-linux-x86_64",
            "args": ["--mcp"],
            "env": {},
            "platform_overrides": overrides,
        },
    },
    "compatibility": {"platforms": platforms},
}
with open(manifest_path, "w", encoding="utf-8") as f:
    json.dump(manifest, f, indent=2, ensure_ascii=False)
    f.write("\n")
PY

bundle="$out_dir/filegram-cli-${version}.mcpb"
npx --yes @anthropic-ai/mcpb validate "$stage/manifest.json"
rm -f "$bundle"
npx --yes @anthropic-ai/mcpb pack "$stage" "$bundle"

python3 - "$bundle" "$work/verify" "$version" "$stage" <<'PY'
import json, os, subprocess, sys, zipfile

bundle, out, version, stage = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]
has_mac = os.path.exists(os.path.join(stage, "server/filegram-cli-macos"))
expected = ["linux", "win32"] + (["darwin"] if has_mac else [])
with zipfile.ZipFile(bundle) as z:
    m = json.loads(z.read("manifest.json"))
    assert m["version"] == version
    assert m["compatibility"]["platforms"] == expected, m["compatibility"]
    for rel in ["server/filegram-cli-linux-x86_64", "server/filegram-cli-windows-x86_64.exe"] + (
        ["server/filegram-cli-macos"] if has_mac else []
    ):
        assert len(z.read(rel)) > 1_000_000
    with open(out, "wb") as f:
        f.write(z.read("server/filegram-cli-linux-x86_64"))

os.chmod(out, 0o755)
ver = subprocess.check_output([out, "--version"], text=True).strip()
msgs = "\n".join([
    json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
    json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
]) + "\n"
res = subprocess.run([out, "--mcp"], input=msgs, text=True, capture_output=True, timeout=15, check=True)
lines = [json.loads(l) for l in res.stdout.strip().splitlines()]
tools = [t["name"] for t in lines[1]["result"]["tools"]]
assert len(tools) == 8, tools
print("Bundle smoke test OK:", ver, "platforms:", expected, "MCP tools:", len(tools))
PY

sha=$(python3 -c "import hashlib; print(hashlib.sha256(open('$bundle', 'rb').read()).hexdigest())")
url="https://github.com/filegram/filegram-cli/releases/download/v${version}/filegram-cli-${version}.mcpb"

PKG_VERSION="$version" PKG_SHA="$sha" PKG_URL="$url" python3 - "$server_json" <<'PY'
import json, os, sys

server = {
    "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
    "name": "io.github.filegram/filegram-cli",
    "title": "Filegram CLI",
    "description": "Disk space analyzer CLI with MCP tools: fast scans, treemap bricks, largest files and volume usage.",
    "repository": {"url": "https://github.com/filegram/filegram-cli", "source": "github"},
    "version": os.environ["PKG_VERSION"],
    "websiteUrl": "https://github.com/filegram/filegram-cli",
    "icons": [
        {
            "src": "https://raw.githubusercontent.com/filegram/filegram-cli/main/assets/icon.png",
            "mimeType": "image/png",
            "sizes": ["512x512"],
        }
    ],
    "packages": [
        {
            "registryType": "mcpb",
            "identifier": os.environ["PKG_URL"],
            "fileSha256": os.environ["PKG_SHA"],
            "transport": {"type": "stdio"},
        }
    ],
}
with open(sys.argv[1], "w", encoding="utf-8") as f:
    json.dump(server, f, indent=2)
    f.write("\n")
PY

echo "Built $bundle (sha256: $sha)"
echo "Wrote $server_json"
