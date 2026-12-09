# Run the Shunt server with rootless Podman

Download `image.txt` and the matching Linux x86-64 CLI archive from the
[Shunt release](https://github.com/dstoc/shunt/releases) you want to run.
Install the CLI on the host. `image.txt` contains the exact image digest.
Run the following commands as the same **non-root user** on a Linux host with
Podman, Bash, OpenSSL and jq. The image runs as UID/GID 10001; Podman manages
the data volume in your user namespace.

## Initialize once

Set `owner_user` and `instance` to the IDs you want. These are local shell
variables used only for initialization. In this example, the owner is `owner`
and the first instance is `work`.

Use a new secrets directory, a new Podman volume, and a new Podman secret
name for each deployment. The commands stop rather than overwrite any of
them. Start with `SHUNT_SERVER_SEED` and `SHUNT_API_KEY` unset.

```bash
(
  set -euo pipefail
  owner_user=owner
  instance=work
  umask 077
  image=$(cat image.txt)
  podman pull --platform linux/amd64 "$image"
  mkdir -m 700 shunt-secrets
  podman volume create shunt-data
  openssl rand -hex 32 > shunt-secrets/server.seed
  podman secret create shunt-server-seed shunt-secrets/server.seed
  fingerprint=$(shunt member key --key-file shunt-secrets/owner.key | jq -er .fingerprint)

  podman run --rm --network none \
    --secret shunt-server-seed,type=mount,uid=10001,gid=10001,mode=0400 \
    --env SHUNT_SERVER_SEED_FILE=/run/secrets/shunt-server-seed \
    --volume shunt-data:/var/lib/shunt "$image" instance init \
    --deployment /var/lib/shunt/deployment --user "$owner_user" \
    --fingerprint "$fingerprint" --initial-instance "$instance"
)
```

Podman mounts the seed as a file readable by the server’s UID. The container
receives the path, not the seed value, in its environment. The owner key stays
on the host; initialization uses only its fingerprint.

Keep a private backup of `shunt-secrets/server.seed` and `shunt-secrets/owner.key`
separate from the data volume. Restart or restore with the **original seed**.
If you restore on another host, create the Podman secret from that backed-up
seed instead of generating a new one.

## Start and connect

```bash
podman run -d --name shunt-server --network host \
  --secret shunt-server-seed,type=mount,uid=10001,gid=10001,mode=0400 \
  --env SHUNT_SERVER_SEED_FILE=/run/secrets/shunt-server-seed \
  --volume shunt-data:/var/lib/shunt "$(cat image.txt)"
curl --fail --retry 10 --retry-connrefused --retry-delay 1 http://127.0.0.1:3000/readyz
SHUNT_SERVER=http://127.0.0.1:3000 SHUNT_API_KEY_FILE="$PWD/shunt-secrets/owner.key" \
  shunt instance list
```

The server listens on `127.0.0.1:3000`. Host networking shares the Linux
engine host’s loopback with the container. With **Podman Machine**, that host
is the Linux VM, not your physical computer; use the CLI inside the VM for
these instructions. Publishing a bridge port does not make a loopback-only
listener reachable. To change the port, append, for example,
`serve --deployment /var/lib/shunt/deployment --listen 127.0.0.1:3010`.
To use a different address in the engine host's network namespace, pass it
via `--listen`. See [remote HTTP and HTTPS](deployments.md) before exposing the
listener or forwarding it out of a Podman VM.

`podman restart shunt-server` retains the seed and volume. To replace the
container, run `podman stop shunt-server`, then `podman rm shunt-server`.
Repeat the start command, not initialization. Keep only one server on the
volume, and use Shunt’s [offline backup procedure](backup-and-restore.md)
before upgrading. Check that the new version supports your database.

Run [runners and executors](runners.md) separately. For local repository
context, the server and executor must see each Git repository at the same
absolute path. For example, add `--volume /srv/git/app:/srv/git/app:ro` to
the server command. The image’s UID 10001 must have read access under the
host’s user-namespace mapping, and Git must trust the repository’s ownership.
Linked worktrees also need their backing Git directory at its original path.
Runs without repository context need no repository mounts.

## Release and first-publish recovery

A release packages the same Linux x86-64 binary in the archive and the
image. It pushes only `ghcr.io/dstoc/shunt:X.Y.Z` (no `latest`) and attaches
`image.txt` beside the archive. Before publishing the draft, the job fetches
the entire digest-pinned image **anonymously from GHCR** into an empty
directory and verifies its platform, version and source revision.

Give the release workflow package-write access. A first GHCR package starts
private. If anonymous verification is the only failure, the release stays
in draft. After the package administrator makes it public, use Skopeo and
rootless Podman to verify the existing artifacts; do not rebuild or push.
Download the existing `image.txt` and matching archive from the draft. From
a checkout of the release tag, run:

```bash
(
  set -euo pipefail
  tag=$(git describe --exact-match --tags HEAD)
  image=$(cat image.txt)
  bash scripts/verify-public-image.sh "$image" "$(git rev-parse HEAD)" "${tag#v}"
  podman pull --platform linux/amd64 "$image"
  bash scripts/container-smoke.sh "$image"
)
```

Verify the matching CLI archive before publishing the existing draft.
For any other failure, inspect the job, draft and registry; do not overwrite
a version tag, replace assets or move the source tag. Keep the release
workflow the only writer of version tags.
