#!/bin/sh
# Offers a release to installed apps. Takes the files CI attached to the release
# in this private repo, builds the Mac version here, signs a list of them all on
# this computer, and publishes both to the public downloads repo. Run it on a Mac
# after the release workflow has finished.
#   packaging/publish-update.sh 0.1.12
set -e
cd "$(dirname "$0")/.."
version=${1:?usage: publish-update.sh <version>}
key=${DESKMESH_UPDATE_KEY:-$HOME/.deskmesh-signing/update.key}
downloads=almasumdev/deskmesh-downloads
tag=v$version
[ -r "$key" ] || { echo "No signing key at $key"; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
gh release download "$tag" --dir "$work"

# For both Mac chips.
git checkout --quiet "$tag"
trap 'git checkout --quiet -; rm -rf "$work"' EXIT
rustup target add aarch64-apple-darwin x86_64-apple-darwin
cargo test --workspace
cargo build --release -p deskmesh-app --target aarch64-apple-darwin
cargo build --release -p deskmesh-app --target x86_64-apple-darwin
lipo -create -output "$work/deskmesh-universal" \
  target/aarch64-apple-darwin/release/deskmesh target/x86_64-apple-darwin/release/deskmesh
DESKMESH_BINARY="$work/deskmesh-universal" zsh packaging/macos/build-app.sh
cp "dist/DeskMesh-$version-macos.zip" "$work/"
rm "$work/deskmesh-universal"
gh release upload "$tag" "$work/DeskMesh-$version-macos.zip" --clobber

list=$work/update.txt
printf 'version = "%s"\n' "$version" > "$list"
entry() {
  file=$work/$2
  [ -f "$file" ] || { echo "Missing $2 in release $tag"; exit 1; }
  sum=$(shasum -a 256 "$file" | cut -d' ' -f1)
  size=$(wc -c < "$file" | tr -d ' ')
  cat >> "$list" <<ENTRY

[[file]]
kind = "$1"
url = "https://github.com/$downloads/releases/download/$tag/$2"
sha256 = "$sum"
size = $size
ENTRY
}
entry macos "DeskMesh-$version-macos.zip"
entry windows "DeskMesh-$version-windows-setup.exe"
entry deb-amd64 "deskmesh-$version-linux-amd64.deb"
entry rpm-x86_64 "deskmesh-$version-linux-x86_64.rpm"

cargo run --quiet -p deskmesh-app --example update_key -- sign "$key" "$list"

gh release create "$tag" --repo "$downloads" --title "DeskMesh $version" --latest \
  --notes "${DESKMESH_NOTES:-DeskMesh $version.}" "$work"/*
echo "Published $tag to $downloads"
