#!/bin/bash
# Publishes the version in Cargo.toml. Installed copies update to it by themselves.
set -euo pipefail
cd "$(dirname "$0")/.."
[ -z "$(git status --porcelain)" ] || { echo "Commit first"; exit 1; }
packaging/bundle.sh
version=$(dist/dropdl.app/Contents/MacOS/dropdl --version)
zip="dropdl-$(uname -m | sed s/arm64/aarch64/).zip"
cd dist
rm -f "$zip" "$zip.sha256"
ditto -ck --keepParent dropdl.app "$zip"
shasum -a 256 "$zip" > "$zip.sha256"
git push
gh release create "v$version" "$zip" "$zip.sha256" --target "$(git rev-parse HEAD)" --title "dropdl $version" --generate-notes
