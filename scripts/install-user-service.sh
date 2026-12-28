#!/usr/bin/env bash
# Build the release binary, install the user service, and keep the dashboard up after reboot.
# The dashboard listens on localhost and on this machine's Tailscale addresses, port 18742.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PORT="${PORT:-18742}"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
UNIT="$UNIT_DIR/rex-agent-monitor.service"

port_owner() {
  ss -ltnpH "sport = :$PORT" 2>/dev/null || true
}

if command -v ss >/dev/null; then
  owner="$(port_owner)"
  if [[ -n "$owner" ]] && ! grep -q 'rex-agent-monit' <<<"$owner"; then
    echo "Port $PORT is already used by another application:" >&2
    echo "$owner" >&2
    echo "Stop that process, or rerun with PORT=<free-port>." >&2
    exit 1
  fi
fi

cd "$ROOT"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
cargo build --release

mkdir -p "$UNIT_DIR"
sed -e "s/PORT=18742/PORT=$PORT/" -e "s|@ROOT@|$ROOT|g" "$ROOT/scripts/rex-agent-monitor.service" > "$UNIT"

systemctl --user daemon-reload
systemctl --user enable --now rex-agent-monitor.service

if command -v loginctl >/dev/null; then
  linger="$(loginctl show-user "$USER" -p Linger --value 2>/dev/null || true)"
  if [[ "$linger" != "yes" ]]; then
    echo "User lingering is off, so the dashboard will not start until you log in."
    echo "Turn it on with:  loginctl enable-linger $USER"
  fi
fi

echo
echo "Local:     http://127.0.0.1:$PORT"
if command -v tailscale >/dev/null; then
  ts_ip="$(tailscale ip -4 2>/dev/null || true)"
  ts_name="$(tailscale status --json 2>/dev/null | sed -n 's/.*"DNSName": "\([^"]*\)\.".*/\1/p' | head -1)"
  if [[ -n "$ts_ip" ]]; then
    echo "Tailscale: http://$ts_ip:$PORT"
  fi
  if [[ -n "$ts_name" ]]; then
    echo "Tailscale: http://$ts_name:$PORT"
  fi
fi
echo "The service is enabled and will start again after a reboot."
