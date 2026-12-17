#!/usr/bin/env bash
# Run from the workspace root. CI uses the workspace version, releases must match it.
set -euo pipefail

tag=$(python3 -B .github/scripts/release_version.py "$@")
ONEDRIVE_RELEASE_VERSION="$tag" cargo build --release --workspace --locked

dist="onedrive-linux-$tag-x86_64"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir "$stage/$dist"
cp target/release/{onedrive-daemon,odctl,onedrive-flyout} "$stage/$dist/"
cp config/systemd/onedrive-linux.service deploy.sh install.sh README.md \
    LICENSE CODE_SIGNING_POLICY.md CONTRIBUTING.md RELEASING.md SECURITY.md "$stage/$dist/"
# Local Dolphin builds leave generated files beside the sources.
git ls-files -z -- assets extensions docs | xargs -0 cp --parents -t "$stage/$dist"

mkdir -p target/dist
tar czf "target/dist/$dist.tar.gz" -C "$stage" "$dist"
(cd target/dist && sha256sum "$dist.tar.gz" > "$dist.tar.gz.sha256")
bash .github/scripts/test_release.sh "$tag"

if [[ -n ${GITHUB_OUTPUT:-} ]]; then
    echo "version=$tag" >> "$GITHUB_OUTPUT"
    echo "archive=target/dist/$dist.tar.gz" >> "$GITHUB_OUTPUT"
fi
