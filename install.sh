#!/bin/sh
# Installs meshcentral-mcp on Linux or macOS: downloads the latest release,
# checks its SHA-256 against the release's SHA256SUMS, runs
# `meshcentral-mcp install` with any arguments given here, then deletes the download.
#
#   curl -fsSL https://raw.githubusercontent.com/DocterDum/MeshCentralMCP/master/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/DocterDum/MeshCentralMCP/master/install.sh | sh -s -- --https --add-to-claude
set -eu

repo=DocterDum/MeshCentralMCP
case "$(uname -s)-$(uname -m)" in
    Linux-x86_64 | Linux-amd64) target=x86_64-unknown-linux-gnu ;;
    Linux-aarch64 | Linux-arm64) target=aarch64-unknown-linux-gnu ;;
    Darwin-x86_64) target=x86_64-apple-darwin ;;
    Darwin-arm64) target=aarch64-apple-darwin ;;
    *) echo "No meshcentral-mcp release for $(uname -s) $(uname -m)" >&2; exit 1 ;;
esac
asset="meshcentral-mcp-$target"
base="https://github.com/$repo/releases/latest/download"

download() {
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL -o "$2" "$1"
    else
        wget -qO "$2" "$1"
    fi
}
sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT INT TERM

echo "Downloading $asset..."
download "$base/$asset" "$dir/meshcentral-mcp"
download "$base/SHA256SUMS" "$dir/SHA256SUMS"

expected=$(awk -v f="$asset" '$2 == f { print tolower($1); exit }' "$dir/SHA256SUMS")
[ -n "$expected" ] || { echo "SHA256SUMS has no entry for $asset" >&2; exit 1; }
actual=$(sha256 "$dir/meshcentral-mcp")
[ "$actual" = "$expected" ] || { echo "$asset does not match SHA256SUMS: not installing" >&2; exit 1; }

chmod +x "$dir/meshcentral-mcp"
# When this script is piped into sh, stdin is the script: give the installer the
# terminal so it can ask about adding it to Claude.
if (exec </dev/tty) 2>/dev/null; then
    "$dir/meshcentral-mcp" install "$@" </dev/tty
else
    "$dir/meshcentral-mcp" install "$@"
fi
