#!/usr/bin/env bash
# Install Rex Agent Monitor for the current user. No root needed.
#   ./install.sh              install or update, and start the service
#   ./install.sh --uninstall  remove it (your config and History stay)
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
bin="$HOME/.local/bin/rex-agent-monitor"
unit="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/rex-agent-monitor.service"
state="${XDG_STATE_HOME:-$HOME/.local/state}/rex-agent-monitor"

if [[ $EUID -eq 0 ]]; then
  echo "Run this as your normal user, not root: it only sees that user's agents." >&2
  exit 1
fi

has_systemd() { command -v systemctl >/dev/null && systemctl --user show-environment >/dev/null 2>&1; }

if [[ "${1:-}" == "--uninstall" ]]; then
  if has_systemd; then systemctl --user disable --now rex-agent-monitor 2>/dev/null || true; fi
  rm -f "$bin" "$unit"
  if has_systemd; then systemctl --user daemon-reload; fi
  echo "Removed. Config and History are still in $state"
  exit 0
fi

install -Dm755 "$here/rex-agent-monitor" "$bin"
if [[ -e "$unit" ]] && ! cmp -s "$here/rex-agent-monitor.service" "$unit"; then
  cp "$unit" "$unit.bak"
  echo "Kept your previous service file as $unit.bak"
fi
install -Dm644 "$here/rex-agent-monitor.service" "$unit"

if has_systemd; then
  systemctl --user daemon-reload
  systemctl --user enable rex-agent-monitor
  systemctl --user restart rex-agent-monitor
  echo "Running. Open http://127.0.0.1:18742"
  echo "To start it at boot without logging in: loginctl enable-linger $USER"
else
  echo "Installed. No systemd user session found, so start it yourself: $bin"
fi
