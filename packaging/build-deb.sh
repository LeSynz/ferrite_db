#!/bin/sh
set -e

here=$(cd "$(dirname "$0")" && pwd)
root=$(dirname "$here")
cd "$root"

cargo build --release

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
arch=$(dpkg --print-architecture)
name=ferrite-db_${version}_${arch}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
pkg=$tmp/$name

install -D -m 0755 target/release/ferrite_db "$pkg/usr/bin/ferrite_db"
install -D -m 0644 "$here/ferrite.service" "$pkg/lib/systemd/system/ferrite.service"
install -D -m 0640 "$here/ferrite.conf" "$pkg/etc/ferrite/ferrite.conf"
install -d -m 0755 "$pkg/DEBIAN"
for script in postinst prerm postrm; do
	install -m 0755 "$here/$script" "$pkg/DEBIAN/$script"
done
echo /etc/ferrite/ferrite.conf >"$pkg/DEBIAN/conffiles"

size=$(du -sk "$pkg/usr" "$pkg/lib" "$pkg/etc" | awk '{ s += $1 } END { print s }')
cat >"$pkg/DEBIAN/control" <<CONTROL
Package: ferrite-db
Version: $version
Architecture: $arch
Maintainer: LeSynz <noreply@localhost>
Installed-Size: $size
Depends: libc6
Section: database
Priority: optional
Description: Mongo-style document database server
 ferrite_db runs as a systemd service and listens on 127.0.0.1:7878 by default.
CONTROL

mkdir -p target/deb
dpkg-deb --root-owner-group --build "$pkg" "target/deb/$name.deb"
# the installer downloads this name from the latest release
cp "target/deb/$name.deb" "target/deb/ferrite-db_${arch}.deb"
echo "target/deb/$name.deb"
