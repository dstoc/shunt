#!/usr/bin/env bash
# Exercise the packaged entry point on a disposable volume without a network.
set -euo pipefail
image=${1:?usage: container-smoke.sh IMAGE}
[[ $(podman info --format '{{.Host.Security.Rootless}}') == true ]] || {
  echo 'Run the container smoke as a rootless Podman user.' >&2
  exit 1
}
tmp=$(mktemp -d)
# Podman assigns fresh names so cleanup can never target a pre-existing volume or container.
volume=
server=
cleanup() {
  if [[ -n "$server" ]]; then podman rm -f "$server" >/dev/null || :; fi
  if [[ -n "$volume" ]]; then podman volume rm "$volume" >/dev/null || :; fi
  rm -rf -- "$tmp"
}
trap cleanup EXIT
volume=$(podman volume create)
mount=(--mount "type=volume,source=$volume,target=/var/lib/shunt")
export SHUNT_SERVER_SEED
SHUNT_SERVER_SEED=$(openssl rand -hex 32)
# Only a short-lived key generator writes to the temporary host directory.
fingerprint=$(podman run --rm --pull=never --network none --userns=keep-id --user "$(id -u):$(id -g)" \
  --volume "$tmp:/keys:Z" "$image" \
  member key --key-file /keys/owner.key | jq -er .fingerprint)
export SHUNT_API_KEY
SHUNT_API_KEY=$(<"$tmp/owner.key")
podman run --rm --pull=never --network none "${mount[@]}" -e SHUNT_SERVER_SEED "$image" \
  instance init --deployment /var/lib/shunt/deployment --user owner \
  --fingerprint "$fingerprint" --initial-instance smoke >/dev/null

cli() {
  podman exec -e SHUNT_API_KEY -e SHUNT_PROJECT=smoke/default \
    -e SHUNT_SERVER=http://127.0.0.1:3000 "$server" shunt "$@"
}
start() {
  # No command override: this checks the non-root image's actual default.
  server=$(podman run -d --pull=never --network none "${mount[@]}" -e SHUNT_SERVER_SEED "$image")
  for ((i = 0; i < 60; i++)); do
    if cli instance list 2>/dev/null | jq -e '. == ["smoke"]' >/dev/null; then return; fi
    sleep 0.25
  done
  podman logs "$server" >&2
  return 1
}
stop() {
  podman stop --time 15 "$server" >/dev/null
  [[ $(podman inspect -f '{{.State.ExitCode}}' "$server") == 0 ]]
  podman rm "$server" >/dev/null
  server=
}

start
id=$(cli issue create --title 'container persistence probe' | jq -er .issue_id)
stop
start
cli issue show "$id" | jq -e '.title == "container persistence probe"' >/dev/null
stop
