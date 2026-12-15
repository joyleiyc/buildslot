#!/bin/sh
# Usage: scripts/package.sh <binary> <rust-target> [distribution-directory]
set -eu
root=$(CDPATH='' cd -- "$(dirname "$0")/.." && pwd -P)
version=$(awk -F '"' '/^version = / {print $2; exit}' "$root/Cargo.toml")
program=${1:?expected release binary}
target=${2:?expected Rust target triple}
out=${3:-$root/dist}
case "$target" in aarch64-apple-darwin|x86_64-apple-darwin|aarch64-unknown-linux-gnu|x86_64-unknown-linux-gnu) ;; *) echo 'Unsupported target' >&2; exit 2 ;; esac
stage=$(mktemp -d "${TMPDIR:-/tmp}/buildslot.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
name="buildslot-v$version-$target"
mkdir -p "$out" "$stage/$name"
install -m 755 "$program" "$stage/$name/buildslot"
install -m 755 "$root/install.sh" "$stage/$name/install.sh"
cp "$root/README.md" "$root/README.zh-CN.md" "$root/TODO.md" "$root/THIRD-PARTY-NOTICES.txt" "$stage/$name/"
cp -R "$root/skills" "$root/adapters" "$stage/$name/"
export COPYFILE_DISABLE=1
# Suppress account-specific owner names and macOS extended attributes.
if [ "$(uname -s)" = Darwin ]; then
    tar --no-mac-metadata --no-xattrs --uid 0 --gid 0 --uname root --gname root -C "$stage" -cf "$stage/archive.tar" "$name"
else
    tar --owner=0 --group=0 --numeric-owner -C "$stage" -cf "$stage/archive.tar" "$name"
fi
gzip -9n < "$stage/archive.tar" > "$out/$name.tar.gz"
