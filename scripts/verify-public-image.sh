#!/usr/bin/env bash
# Fetch every layer of the exact release without credentials or a local image cache.
set -euo pipefail
pinned=${1:?usage: verify-public-image.sh IMAGE@DIGEST SOURCE_SHA VERSION}
sha=${2:?expected source commit}
version=${3:?expected version}
[[ "$pinned" =~ ^ghcr\.io/dstoc/shunt@sha256:[0-9a-f]{64}$ ]]
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
skopeo copy --src-no-creds --preserve-digests "docker://$pinned" "dir:$tmp"
(cd "$tmp"; printf '%s  manifest.json\n' "${pinned##*@sha256:}" | sha256sum --check --status)
skopeo inspect --config "dir:$tmp" | jq -e --arg sha "$sha" --arg version "$version" \
  '.os == "linux" and .architecture == "amd64" and
   .config.Labels["org.opencontainers.image.revision"] == $sha and
   .config.Labels["org.opencontainers.image.version"] == $version' >/dev/null
