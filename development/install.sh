#!/bin/sh
set -eu

repo="cmyolo441-coder/rust1"
version="${INTERPRETER_RS_VERSION:-latest}"
os="$(uname -s)"
arch="$(uname -m)"

case "$os:$arch" in
    Linux:x86_64|Linux:amd64)
        target="x86_64-unknown-linux-gnu"
        ;;
    Darwin:x86_64|Darwin:amd64)
        target="x86_64-apple-darwin"
        ;;
    Darwin:arm64|Darwin:aarch64)
        target="aarch64-apple-darwin"
        ;;
    *)
        printf 'Unsupported platform: %s %s\n' "$os" "$arch" >&2
        exit 1
        ;;
esac

if [ "$version" = "latest" ]; then
    url="https://github.com/$repo/releases/latest/download/interpreter-rs-$target.tar.gz"
else
    url="https://github.com/$repo/releases/download/$version/interpreter-rs-$target.tar.gz"
fi

tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT HUP INT TERM
curl --fail --location --silent --show-error "$url" -o "$tmp_dir/archive.tar.gz"
tar -xzf "$tmp_dir/archive.tar.gz" -C "$tmp_dir"

install_dir="${INTERPRETER_RS_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$install_dir"
install -m 755 "$tmp_dir/interpreter-rs" "$install_dir/interpreter-rs"

printf 'Installed interpreter-rs to %s/interpreter-rs\n' "$install_dir"
printf 'Set OPENROUTER_API_KEY in your environment, then run: interpreter-rs\n'
