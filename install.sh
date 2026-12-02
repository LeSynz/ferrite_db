#!/bin/sh
# installs the latest ferrite_db release as a service on Debian or Ubuntu
set -e

if ! command -v apt-get >/dev/null 2>&1; then
	echo "this installer needs apt (Debian or Ubuntu)" >&2
	exit 1
fi

arch=$(dpkg --print-architecture)
url=https://github.com/LeSynz/ferrite_db/releases/latest/download/ferrite-db_${arch}.deb
deb=$(mktemp --suffix=.deb)
trap 'rm -f "$deb"' EXIT

curl -fsSL -o "$deb" "$url"
if [ "$(id -u)" -eq 0 ]; then
	apt-get install -y "$deb"
else
	sudo apt-get install -y "$deb"
fi

echo "ferrite_db is running: systemctl status ferrite, config in /etc/ferrite/ferrite.conf"
