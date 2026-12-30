#!/bin/bash
# Publishes the version in Cargo.toml. Installed copies update to it by themselves,
# but only if it's signed with this key. Back the key up and never upload it.
set -euo pipefail
key="$HOME/.ssh/dropdl_release"
cd "$(dirname "$0")/.."
[ -z "$(git status --porcelain)" ] || { echo "Commit first"; exit 1; }
packaging/bundle.sh
version=$(dist/dropdl.app/Contents/MacOS/dropdl --version)
zip="dropdl-$(uname -m | sed s/arm64/aarch64/).zip"
cd dist
rm -f "$zip" "$zip.sha256" "$zip.sig"
ditto -ck --keepParent dropdl.app "$zip"
shasum -a 256 "$zip" > "$zip.sha256"
ssh-keygen -Y sign -f "$key" -n dropdl "$zip"
git push
gh release create "v$version" "$zip" "$zip.sha256" "$zip.sig" --target "$(git rev-parse HEAD)" --title "dropdl $version" --generate-notes
