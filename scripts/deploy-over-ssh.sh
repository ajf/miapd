#!/usr/bin/env bash
# Copy the packaged miapd SWIX to a switch and (re)install it over SSH.
#
# Usage: deploy-over-ssh.sh <switch-host>     (e.g. admin@10.0.0.1)
# Extra ssh/scp flags (a key, a port) go in $MIAPD_SSH_OPTS.
#
# Installs the extension, persists it across reboots, and bounces
# `daemon miapd` if it's configured. The daemon's config itself is not
# touched -- see the README for the `daemon miapd` config snippet.
set -euo pipefail

switch="${1:?usage: deploy-over-ssh.sh <switch-host>}"
ssh_opts=(${MIAPD_SSH_OPTS:-})

swix_dir="$(dirname "$0")/../target/swix"
swix_path="$(ls -t "$swix_dir"/miapd-*.swix 2>/dev/null | head -1 || true)"
if [ -z "$swix_path" ]; then
    echo "deploy-over-ssh.sh: no SWIX in $swix_dir -- run package-swix.sh first" >&2
    exit 1
fi
swix="$(basename "$swix_path")"

run_cli() {
    ssh "${ssh_opts[@]}" "$switch" "$@"
}

echo "deploying $swix to $switch"
scp "${ssh_opts[@]}" "$swix_path" "$switch:/mnt/flash/$swix"

# Uninstall any previously installed miapd extension (same or older
# version) so the new RPM's files replace it cleanly.
installed="$(run_cli "show extensions | include miapd" 2>/dev/null | awk '/miapd.*swix/ {print $1}' || true)"
for old in $installed; do
    echo "uninstalling previous extension $old"
    run_cli >/dev/null <<EOF || true
no extension $old
delete extension:$old
EOF
done

run_cli >/dev/null <<EOF
copy flash:$swix extension:
extension $swix
copy installed-extensions boot-extensions
EOF

run_cli "show extensions | include $swix"

# Bounce the daemon if it's configured so it picks up the new binary.
if run_cli "show running-config section daemon miapd" 2>/dev/null | grep -q "^daemon miapd"; then
    echo "restarting daemon miapd"
    run_cli >/dev/null <<EOF
configure
daemon miapd
shutdown
no shutdown
end
EOF
fi

echo "deployed $swix"
