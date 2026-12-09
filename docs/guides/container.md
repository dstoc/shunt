# Run the Shunt server in a container

Download `image.txt` from the [Shunt release](https://github.com/dstoc/shunt/releases)
you want to run. It contains a digest-pinned `ghcr.io/dstoc/shunt@sha256:…`
reference for Linux x86-64. The same release provides the matching `shunt`
CLI archive. These commands use Docker on Linux; run them on the server host.

## Initialize once

Install the matching CLI on the host. Create a private directory for the
owner key and the server seed. Keep a separate, secure backup of both.

```bash
image=$(cat image.txt)
docker pull --platform linux/amd64 "$image"
umask 077
mkdir -m 700 shunt-secrets
openssl rand -hex 32 > shunt-secrets/server.seed
fingerprint=$(shunt member key --key-file shunt-secrets/owner.key | jq -er .fingerprint)

docker volume create shunt-data
export SHUNT_SERVER_SEED="$(cat shunt-secrets/server.seed)"
docker run --rm --network none -e SHUNT_SERVER_SEED \
  --mount type=volume,source=shunt-data,target=/var/lib/shunt \
  "$image" instance init --deployment /var/lib/shunt/deployment \
  --user owner --fingerprint "$fingerprint" --initial-instance work
```

Only the fingerprint enters the deployment. The owner key is for clients;
do not mount it in the server. Supply the **same** seed whenever you open the
deployment, including after replacing the container. It is not in the volume
backup or the image. Restrict access to the container engine: its administrators
can inspect the container environment.

## Start, connect, and restart

```bash
docker run -d --name shunt-server --network host -e SHUNT_SERVER_SEED \
  --mount type=volume,source=shunt-data,target=/var/lib/shunt "$image"
unset SHUNT_SERVER_SEED
curl --fail http://127.0.0.1:3000/readyz
SHUNT_SERVER=http://127.0.0.1:3000 SHUNT_API_KEY="$(cat shunt-secrets/owner.key)" \
  shunt instance list
```

The default command starts only the server and listens on `127.0.0.1:3000`.
Shunt refuses a non-loopback listener. Linux host networking makes that
loopback available to the host CLI; publishing a port from a bridge network
does **not** expose the container's loopback. To change the port, append, for
example, `serve --deployment /var/lib/shunt/deployment --listen 127.0.0.1:3010`.

`docker restart shunt-server` retains its configured seed and volume. To
replace the container, stop it cleanly, remove only the container, then repeat
the start command with the original seed and volume. Keep only one server on
that volume. Use Shunt's [offline backup procedure](backup-and-restore.md);
check the target version's database compatibility before upgrading. Do not
delete the volume or initialize it again.

Run [runners and executors](runners.md) separately. If you declare local
repository context, the server must be able to read each Git repository at
the **same absolute path** as its executor. For example, add
`--mount type=bind,source=/srv/git/app,target=/srv/git/app,readonly` to the
server start command. UID 10001 must be able to read the repo and Git must
trust its ownership. Linked worktrees also need their backing Git directory
at its original path. No repository mount is needed when no checkout is
declared.

## Release artifacts

Merging a Release Please release PR creates a source tag and draft release.
The release job builds the locked binary for Linux x86-64, packages that
binary in both the archive and the image, and checks that an initialized
deployment survives replacing the container. It publishes only
`ghcr.io/dstoc/shunt:X.Y.Z`, never `latest`, and attaches the digest as
`image.txt` beside the CLI archive before publishing the draft.

The repository's release workflow must have package write access; configure
package visibility for the intended readers. Keep it the only writer of
version tags: a tag-existence check cannot serialize independent registry
writers. If publication fails, inspect the draft and registry. Do not replace
an existing tag or release asset to retry. Use the digest rather than a tag to
pin a deployment.
