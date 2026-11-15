#!/bin/zsh
# Sets up, on a build machine, the signing identity that build-app.sh looks for.
# The values come from GitHub secrets. Without them the build stops: signed ad
# hoc, the app would lose its Accessibility and Input Monitoring permissions on
# every update.
set -e
if [ -z "$SIGNING_P12" ]; then
  echo "No signing secrets (MAC_SIGNING_P12, MAC_SIGNING_PASSWORD, MAC_SIGNING_FINGERPRINT)."
  exit 1
fi
dir=$HOME/.deskmesh-signing
mkdir -p "$dir"; chmod 700 "$dir"
print -r -- "$SIGNING_PASSWORD" > "$dir/password"; chmod 600 "$dir/password"
print -r -- "$SIGNING_FINGERPRINT" > "$dir/fingerprint"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
print -r -- "$SIGNING_P12" | base64 --decode > "$work/id.p12"
security create-keychain -p "$SIGNING_PASSWORD" "$dir/signing.keychain-db"
security set-keychain-settings "$dir/signing.keychain-db"
security unlock-keychain -p "$SIGNING_PASSWORD" "$dir/signing.keychain-db"
security import "$work/id.p12" -k "$dir/signing.keychain-db" -P "$SIGNING_PASSWORD" -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$SIGNING_PASSWORD" "$dir/signing.keychain-db" >/dev/null
