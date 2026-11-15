#!/bin/sh
# Offers a release to installed apps. Takes the files the release workflow
# attached to the release, checks the Mac app carries the usual signature, signs
# a list of them all on this computer, and publishes both to the downloads repo.
# Run it on a Mac after the release workflow has finished. The key that signs the
# list never leaves this computer.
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

# A Mac app signed any other way would lose its permissions when it updates.
check=$(mktemp -d)
ditto -x -k "$work/DeskMesh-$version-macos.zip" "$check"
codesign --verify --strict "$check/DeskMesh.app"
(cd "$check" && codesign -d --extract-certificates DeskMesh.app)
signed=$(openssl x509 -inform DER -in "$check/codesign0" -noout -fingerprint -sha1 | sed 's/.*=//; s/://g')
rm -rf "$check"
expected=$(cat "$HOME/.deskmesh-signing/fingerprint")
[ "$signed" = "$expected" ] || { echo "The Mac app is signed with $signed, not $expected"; exit 1; }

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
