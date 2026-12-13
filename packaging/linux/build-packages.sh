#!/bin/sh
# Builds dist/deskmesh-<version>-linux-<arch>.deb and a .tar.gz of the same files.
set -e
cd "$(dirname "$0")/../.."
version=$(awk -F'"' '/^version = /{print $2; exit}' Cargo.toml)
target_dir=${CARGO_TARGET_DIR:-target}
arch=$(dpkg --print-architecture)
cargo build --release -p deskmesh-app

root=$(mktemp -d)
install -Dm755 "$target_dir/release/deskmesh" "$root/usr/bin/deskmesh"
install -Dm644 crates/deskmesh-app/ui/icon.png "$root/usr/share/icons/hicolor/256x256/apps/deskmesh.png"
install -Dm644 LICENSE "$root/usr/share/doc/deskmesh/LICENSE"
install -Dm644 crates/deskmesh-app/ui/fonts/OFL.txt "$root/usr/share/doc/deskmesh/Figtree-OFL.txt"
install -Dm644 packaging/linux/app.deskmesh.DeskMesh.desktop "$root/usr/share/applications/app.deskmesh.DeskMesh.desktop"
# Rules for the firewall, for anyone who turns one on. They open nothing until then.
install -Dm644 packaging/linux/firewalld-deskmesh.xml "$root/usr/lib/firewalld/services/deskmesh.xml"
install -Dm644 packaging/linux/ufw-deskmesh "$root/etc/ufw/applications.d/deskmesh"

mkdir -p dist
tar -czf "dist/deskmesh-$version-linux-$arch.tar.gz" -C "$root" usr

mkdir -p "$root/DEBIAN"
cat > "$root/DEBIAN/control" <<CONTROL
Package: deskmesh
Version: $version
Architecture: $arch
Maintainer: DeskMesh
Section: utils
Priority: optional
Depends: libc6 (>= 2.39), libfontconfig1, libxkbcommon-x11-0, libgl1, libpipewire-0.3-0t64 | libpipewire-0.3-0
Recommends: libxcursor1, libxi6, libxrandr2
Description: One keyboard and mouse across all your computers
 Use one keyboard and mouse across your computers on the same network, and
 copy on one and paste on another.
CONTROL
dpkg-deb --root-owner-group --build "$root" "dist/deskmesh-$version-linux-$arch.deb"

# Fedora and similar. Skipped if this computer has no tool to build one.
if command -v rpmbuild >/dev/null; then
  rpm_root=$(mktemp -d)
  cat > "$rpm_root/deskmesh.spec" <<SPEC
Name: deskmesh
Version: $version
Release: 1
Summary: One keyboard and mouse across all your computers
License: PolyForm-Noncommercial-1.0.0
AutoReqProv: no
Requires: fontconfig, libxkbcommon-x11, mesa-libGL, pipewire-libs

%description
Use one keyboard and mouse across your computers on the same network, and
copy on one and paste on another.

%install
cp -a "$root/usr" "$root/etc" %{buildroot}/
rm -rf %{buildroot}/DEBIAN

%files
/usr/bin/deskmesh
/usr/share/doc/deskmesh/LICENSE
/usr/share/doc/deskmesh/Figtree-OFL.txt
/usr/share/icons/hicolor/256x256/apps/deskmesh.png
/usr/share/applications/app.deskmesh.DeskMesh.desktop
/usr/lib/firewalld/services/deskmesh.xml
/etc/ufw/applications.d/deskmesh
SPEC
  rpmbuild -bb --define "_topdir $rpm_root" --define "_rpmdir $PWD/dist" \
    --define "_build_name_fmt deskmesh-$version-linux-%%{ARCH}.rpm" "$rpm_root/deskmesh.spec" >/dev/null
fi
echo "Built the packages in dist/"
