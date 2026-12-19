#!/bin/zsh
# Builds dist/DeskMesh-<version>-macos.zip. Outside CI only the zip is kept, so no
# second DeskMesh.app stays on this Mac.
# It isn't notarized, so macOS asks for confirmation on first open elsewhere.
set -e
root=${0:A:h:h:h}
cd "$root"
version=$(awk -F'"' '/^version = /{print $2; exit}' Cargo.toml)
# DESKMESH_BINARY uses a program already built, such as one for both Mac chips.
binary=${DESKMESH_BINARY:-}
if [ -z "$binary" ]; then
  cargo build --release -p deskmesh-app
  binary=target/release/deskmesh
fi
app=dist/DeskMesh.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/deskmesh"
cp LICENSE "$app/Contents/Resources/LICENSE"
cp crates/deskmesh-app/ui/fonts/OFL.txt "$app/Contents/Resources/Figtree-OFL.txt"

iconset=$(mktemp -d)/DeskMesh.iconset
mkdir -p "$iconset"
for size in 16 32 64 128 256; do
  sips -z $size $size crates/deskmesh-app/ui/icon.png --out "$iconset/icon_${size}x${size}.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/DeskMesh.icns"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>DeskMesh</string>
  <key>CFBundleDisplayName</key><string>DeskMesh</string>
  <key>CFBundleIdentifier</key><string>app.deskmesh.DeskMesh</string>
  <key>CFBundleExecutable</key><string>deskmesh</string>
  <key>CFBundleIconFile</key><string>DeskMesh</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSAppNapIsDisabled</key><true/>
  <key>LSUIElement</key><true/>
</dict>
</plist>
PLIST

# With the identity from signing-setup.sh, a rebuild keeps the app's permissions.
signing=$HOME/.deskmesh-signing
if [ -e "$signing/signing.keychain-db" ]; then
  security unlock-keychain -p "$(<"$signing/password")" "$signing/signing.keychain-db"
  fingerprint=$(<"$signing/fingerprint")
  # codesign only finds an identity on the search list, so it is on it just for this.
  searched=(${(f)"$(security list-keychains -d user | tr -d ' "')"})
  trap 'security list-keychains -d user -s $searched' EXIT
  security list-keychains -d user -s $searched "$signing/signing.keychain-db"
  codesign --force --deep --sign "$fingerprint" --identifier app.deskmesh.DeskMesh \
    -r="designated => identifier \"app.deskmesh.DeskMesh\" and certificate leaf = H\"$fingerprint\"" "$app"
  security list-keychains -d user -s $searched
  trap - EXIT
else
  echo "No signing identity, so signing ad hoc: this build will need its permissions granted again."
  codesign --force --deep --sign - --identifier app.deskmesh.DeskMesh "$app"
fi
ditto -c -k --keepParent "$app" "dist/DeskMesh-$version-macos.zip"
# macOS gives the Local Network permission to an app by its identifier, so a
# second DeskMesh.app on this Mac can take it from the installed one.
if [ -z "${CI:-}" ]; then
  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -u "$app" 2>/dev/null || true
  rm -rf "$app"
  echo "Built dist/DeskMesh-$version-macos.zip (the .app isn't kept)"
else
  echo "Built $app and dist/DeskMesh-$version-macos.zip"
fi
