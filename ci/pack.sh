#!/usr/bin/env bash
# Packs target/release binaries and web/dist into dist/ for one platform:
#   dist/onehall-<version>-<platform>.tar.gz   bin/, web/, VERSION, SOURCE
#   dist/SHA256SUMS  dist/SOURCE
# Usage: ci/pack.sh <platform>
set -euo pipefail
platform="$1"
version=$(grep -m1 '^version' Cargo.toml | sed 's/.*"\(.*\)".*/\1/')
ext=""
case "$platform" in windows-*) ext=".exe" ;; esac
name="onehall-${version}-${platform}"
rm -rf dist stage
mkdir -p "dist" "stage/${name}/bin"
for b in onehall onehall-server onehall-mcp; do
  cp "target/release/${b}${ext}" "stage/${name}/bin/"
done
case "$platform" in
  macos-*|windows-*) cp "target/release/onehall-tray${ext}" "stage/${name}/bin/" ;;
esac
cp -R web/dist "stage/${name}/web"
cp SOURCE "stage/${name}/SOURCE"
printf '%s\n' "$version" > "stage/${name}/VERSION"
tar -czf "dist/${name}.tar.gz" -C stage "${name}"
cp SOURCE dist/SOURCE
cd dist
if command -v sha256sum >/dev/null; then sha256sum "${name}.tar.gz" SOURCE > SHA256SUMS; else shasum -a 256 "${name}.tar.gz" SOURCE > SHA256SUMS; fi
cat SHA256SUMS
