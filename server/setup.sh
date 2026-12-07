#!/bin/sh
# server/setup.sh (ours, step 6, 2026-11-30): sets up sc64-server on a fresh Ubuntu 24.04 server, as root.
# Upload first, into /root/sc64-upload/: the Linux program (sc64-server), sc64-server.service, this file,
# and optionally files/ (what tools/publish.ps1 wrote into publish/). Then: sh /root/sc64-upload/setup.sh
# Safe to run again: it replaces the program and the update files, and keeps the data (accounts, replays, certificate).
set -eu
U=/root/sc64-upload
install -m 755 "$U/sc64-server" /usr/local/bin/sc64-server
id sc64 >/dev/null 2>&1 || useradd --system --home /var/lib/sc64 --create-home --shell /usr/sbin/nologin sc64
mkdir -p /var/lib/sc64/data/files
if [ -d "$U/files" ]; then cp "$U"/files/* /var/lib/sc64/data/files/; fi
chown -R sc64:sc64 /var/lib/sc64
install -m 644 "$U/sc64-server.service" /etc/systemd/system/sc64-server.service
systemctl daemon-reload
systemctl enable sc64-server
systemctl restart sc64-server
ufw allow 22/tcp >/dev/null
ufw allow 16500/tcp >/dev/null
ufw allow 16501/udp >/dev/null
ufw --force enable >/dev/null
sleep 2
systemctl is-active sc64-server
ufw status
journalctl -u sc64-server -n 10 --no-pager
