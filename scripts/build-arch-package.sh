#!/usr/bin/env bash
# Turn the tarball from build-release.sh into dist/*.pkg.tar.zst, then test installing and
# removing it, all inside a clean Arch container (docker or podman).
set -euo pipefail
cd "$(dirname "$0")/.."

version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
engine=""
for e in docker podman; do
  if "$e" info >/dev/null 2>&1; then engine="$e"; break; fi
done
[[ -n "$engine" ]] || { echo "Needs a running docker or podman." >&2; exit 1; }
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

cp "dist/rex-agent-monitor-$version-linux-x86_64.tar.gz" packaging/arch/rex-agent-monitor.install "$work/"
cp packaging/arch/rex-agent-monitor.service "$work/arch.service"
sed "s/^pkgver=.*/pkgver=$version/" packaging/arch-bin/PKGBUILD > "$work/PKGBUILD"

cat > "$work/run.sh" <<'IN'
set -euo pipefail
useradd -m build
cp -r /in /home/build/pkg
chown -R build /home/build/pkg
cd /home/build/pkg
runuser -u build -- makepkg --nodeps
pacman -U --noconfirm ./*.pkg.tar.zst
PORT=18742 timeout 5 rex-agent-monitor & sleep 2
curl -fsS http://127.0.0.1:18742/ | grep -q 'Agent Monitor'
curl -fsS http://127.0.0.1:18742/api/hibernate | grep -q '"enabled":false'
wait || true
pacman -R --noconfirm rex-agent-monitor
test ! -e /usr/bin/rex-agent-monitor
echo "Arch package: built, installed, ran and removed"
IN
mkdir -p dist
id="$("$engine" create -i docker.io/library/archlinux:base-devel bash /in/run.sh)"
"$engine" cp "$work/." "$id:/in"
"$engine" start -a "$id"
"$engine" cp "$id:/home/build/pkg/rex-agent-monitor-$version-1-x86_64.pkg.tar.zst" dist/
"$engine" rm "$id" >/dev/null
echo "dist/rex-agent-monitor-$version-1-x86_64.pkg.tar.zst"
