#!/usr/bin/env bash
# Test only a trusted local build. Check the exact manifest before running its installer.
set -euo pipefail

tag=${1:?expected a release tag}
[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || exit 1
dist="onedrive-linux-$tag-x86_64"
archive="$dist.tar.gz"
cd target/dist
actual=$(sha256sum "$archive")
if [[ "$actual" != "$(<"$archive.sha256")" ]]; then
    echo "Release checksum mismatch for $archive" >&2
    exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
tar xzf "$archive" -C "$work"
cd "$work/$dist"
mkdir -m 700 "$work"/{home,run,bin}
# Guard against accidental contact with a real user manager.
ln -s /usr/bin/true "$work/bin/systemctl"
env -i HOME="$work/home" XDG_RUNTIME_DIR="$work/run" PATH="$work/bin:/usr/bin:/bin" \
    TAG="$tag" timeout -k 5s 60s dbus-run-session -- bash -euo pipefail <<'SMOKE'
trap 'echo "Release check failed during $phase (session line $LINENO)" >&2' ERR
phase="test setup"
command -v fusermount3 >/dev/null
umask 077
config="$HOME/.config/onedrive-linux"
mkdir -p "$config"
cat > "$config/config.toml" <<CONFIG
client_id = "smoke-test"
sync_dir = "$HOME/smoke-sync"
on_demand = false
CONFIG
# An expired, empty credential with no refresh option fails locally before HTTP.
echo '{"access_token":"","expires_at":"2000-01-01T00:00:00Z","token_type":"Bearer","scope":""}' > "$config/tokens.json"

phase="offline documentation"
for doc in LICENSE CODE_SIGNING_POLICY.md docs/{CONTEXT,PLATFORMS,TOOLS}.md; do
    test -s "$doc"
done
phase="local installation"
./install.sh --local --no-service </dev/null
bin="$HOME/.local/bin"
for name in onedrive-daemon odctl onedrive-flyout; do
    phase="checking $name"
    test -x "$bin/$name"
    cmp "$name" "$bin/$name"
done
share="$HOME/.local/share"
phase="icon installation"
for icon in assets/onedrive-linux.svg assets/icons/onedrive-{cloud,partial,upload}.svg; do
    cmp "$icon" "$share/icons/hicolor/scalable/apps/${icon##*/}"
done
phase="installed user unit"
cmp onedrive-linux.service "$HOME/.config/systemd/user/onedrive-linux.service"
grep -Fxq 'ExecStart=%h/.local/bin/onedrive-daemon' onedrive-linux.service
phase="launcher and CLI checks"
grep -Fxq "Exec=$bin/onedrive-flyout" "$share/applications/onedrive-linux.desktop"
grep -Fxq "Exec=$bin/odctl sync %f" "$share/kio/servicemenus/onedrive.desktop"
test "$("$bin/odctl" --version)" = "odctl $TAG"

phase="daemon startup"
cd "$HOME"
"$bin/onedrive-daemon" </dev/null >/dev/null 2>&1 &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true' EXIT
for attempt in {1..100}; do
    if "$bin/odctl" status >/dev/null 2>&1; then
        test -d "$HOME/smoke-sync"
        phase="aggregate diagnostics"
        metrics=$("$bin/odctl" metrics)
        [[ $metrics == $'items=0\ninodes=0\ncache_files=0\ncache_bytes=0\npending_uploads=0\ndelta_polls='* ]]
        [[ ${metrics##*=} =~ ^[0-9]+$ ]]
        phase="daemon shutdown"
        kill -TERM "$daemon"
        wait "$daemon"
        trap - EXIT
        echo "Release $TAG passed installation, D-Bus and shutdown checks."
        exit 0
    fi
    kill -0 "$daemon" || break
    sleep 0.1
done
echo 'Installed daemon did not answer odctl status' >&2
exit 1
SMOKE
