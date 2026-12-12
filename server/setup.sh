#!/bin/sh
# server/setup.sh (ours, step 6, 2026-11-30): sets up sc64-server on a fresh Ubuntu 24.04 server, as root.
# Upload first, into /root/sc64-upload/: the Linux program (sc64-server), sc64-server.service, this file,
# and optionally files/ (what tools/publish.ps1 wrote into publish/). Then: sh /root/sc64-upload/setup.sh
# Safe to run again: it replaces the program and the update files, and keeps the data (accounts, replays, certificate).
# (0.7.5) `sh setup.sh limits` does only the two limits below on a server already set up: no program, no restart (the
# open-files limit counts from the server's next restart; the firewall's at once). Safe to run again.
set -eu
U=/root/sc64-upload

# (0.7.5) The server's open files: 65536 (the default 1024 ran out on 2026-12-11, on connections that never closed).
# A drop-in beside the unit, so it stays whatever the unit file is.
open_files() {
  mkdir -p /etc/systemd/system/sc64-server.service.d
  printf '%s\n' '# (sc64 0.7.5) open files: the connections, the database and the files it serves' '[Service]' 'LimitNOFILE=65536' \
    > /etc/systemd/system/sc64-server.service.d/limits.conf
  systemctl daemon-reload
}

# (0.7.5) At most 64 connections at once from one address to the API's port, in the firewall too (the server keeps its
# own limit, src/guard.rs; this one turns the extras away before they reach it). In ufw's before.rules, at the end of
# its filter table, so it stays after a reboot or a ufw reload; added once. The web server on this machine reaches the
# API over the loopback, which ufw lets through before this rule.
api_cap() {
  f=/etc/ufw/before.rules
  if ! grep -q 'sc64-api-cap' "$f"; then
    awk '/^\*filter/ { inf = 1 }
         inf && !done && /^COMMIT/ {
           print "# sc64-api-cap (0.7.5): at most 64 connections at once from one address to the API"
           print "-A ufw-before-input -p tcp --dport 16500 --syn -m connlimit --connlimit-above 64 --connlimit-mask 32 -j REJECT --reject-with tcp-reset"
           done = 1
         }
         { print }' "$f" > "$f.sc64"
    grep -q 'sc64-api-cap' "$f.sc64"
    cat "$f.sc64" > "$f"
    rm -f "$f.sc64"
  fi
}

if [ "${1:-}" = "limits" ]; then
  open_files
  api_cap
  ufw reload >/dev/null
  echo "== open files (from the next restart)"; systemctl show sc64-server -p LimitNOFILE
  echo "== firewall"; iptables -S ufw-before-input | grep -- '--dport 16500'
  exit 0
fi

install -m 755 "$U/sc64-server" /usr/local/bin/sc64-server
id sc64 >/dev/null 2>&1 || useradd --system --home /var/lib/sc64 --create-home --shell /usr/sbin/nologin sc64
mkdir -p /var/lib/sc64/data/files
if [ -d "$U/files" ]; then cp "$U"/files/* /var/lib/sc64/data/files/; fi
chown -R sc64:sc64 /var/lib/sc64
install -m 644 "$U/sc64-server.service" /etc/systemd/system/sc64-server.service
open_files
systemctl enable sc64-server
systemctl restart sc64-server
ufw allow 22/tcp >/dev/null
ufw allow 16500/tcp >/dev/null
ufw allow 16501/udp >/dev/null
api_cap
ufw --force enable >/dev/null
ufw reload >/dev/null
sleep 2
systemctl is-active sc64-server
ufw status
journalctl -u sc64-server -n 10 --no-pager
