# RemoteKVM on Anchras

[remotekvm.anchras.com](https://remotekvm.anchras.com/health) runs on
`anchras-prod` as a separate Docker Compose project alongside Anchras
Workspaces. The public Caddy listener forwards HTTPS and WebSocket upgrades to
`127.0.0.1:8490`. PostgreSQL 17 has its own persistent volume and no published
port. One replica owns the WebSockets and pending sign-ins in memory. Restarting
it interrupts active connections and discards pending logins.

## Account registration

Use a platform operator signed in by passkey. Check the active profile and
the existing registration before changing it.

```sh
export ANCHRAS_PROFILE=remotekvm-prod
anchras whoami -o json
anchras admin sign-in-clients list
```

The product name is `RemoteKVM`, its audience is `remotekvm-api` and its only
redirect URI is `https://remotekvm.anchras.com/auth/anchras/callback`.
Never create a second registration for an upgrade. Capture the one-time output
of a registration or secret rotation directly in Vaultwarden.

The [account proxy](../../deploy/anchras/account.caddy) connects to Anchras
Platform through its internal ingress and serves only discovery, public keys
and token exchange. It preserves the production issuer and hostname. The
server trusts the proxy's public CA through a read-only volume. The browser
uses the public Anchras authorization page.

## Build and update

Use a clean checkout of the intended revision. The following build sends only
tracked server inputs to the production Docker builder. The image tag is the
first 16 characters of the Git tree ID.

```sh
set -eo pipefail
release=$(git rev-parse --short=16 'HEAD^{tree}')
git archive HEAD .dockerignore Cargo.toml Cargo.lock \
  apps/agent/Cargo.toml apps/client/Cargo.toml apps/server/Cargo.toml \
  apps/server/Dockerfile apps/server/migrations apps/server/src crates | \
  ssh -o StrictHostKeyChecking=yes deploy@anchras-prod \
  "docker build -t remotekvm-server:$release -f apps/server/Dockerfile -"
```

The host directory `/etc/anchras-remotekvm` contains the files from
[deploy/anchras](../../deploy/anchras) and a root-owned, mode 0600
`release.env`. Keep that file out of Git and Docker build contexts.
Use the Vaultwarden items below with the prefix `anchras-prod: RemoteKVM `.
Stream secrets over SSH stdin. Never print expanded Compose configuration.

| Setting | Source |
|---|---|
| `RELEASE` | Immutable local image tag |
| `DB_PASSWORD` | `db-password` password, generated as hex for the database URI |
| `JWT_SECRET` | `jwt-secret` password |
| `ANCHRAS_CLIENT_ID` | `client-secret` username |
| `ANCHRAS_CLIENT_SECRET` | `client-secret` password |

Back up PostgreSQL before an upgrade and verify the backup can be restored.
Record the previous release, update only `RELEASE` in the protected file and
apply any reviewed Compose changes. On the host, run as root

```sh
cd /etc/anchras-remotekvm
docker compose --env-file release.env config -q
docker compose --env-file release.env up -d --wait
curl -fsS http://127.0.0.1:8490/health
```

Restore the previous image tag and run the same commands to roll back if
the schema remains compatible. Keep the database volume in place. Changing
the PostgreSQL initialization password in the file alone does not rotate
the existing database role.

## Public route

The DNS A and AAAA records point directly to the Anchras production host.
The HTTPS front imports `remotekvm.caddy` from its mounted
`/etc/caddy/sites.d` directory. Only change that fragment when the route
changes. Validate the complete Caddy configuration before a graceful reload.
Keep URLs with query strings out of logs because they can contain credentials.

## Verify

1. Check public `GET /health` for HTTP 200 and `dependencies.database = ok`.
   Confirm unauthenticated `GET /api/me` returns 401.
2. Run `node scripts/hosted-smoke.mjs` with Node 22 or newer and complete
   Anchras sign-in in the browser on the same machine. The script checks
   the authenticated profile, creates one temporary machine, relays two
   simulated offers and answers over WSS, checks session teardown and removes
   the machine. It does not access a desktop or save the session locally.
3. For real media, register an agent with its own registration token and
   `--server-url wss://remotekvm.anchras.com/agent`. The client defaults to
   the production origin. Use **Continue with Anchras** to open the dashboard.
   For an isolated local exercise see [STATUS.md](../../STATUS.md).

## Identity and session scope

RemoteKVM checks issuer, audience, signature, nonce and verified email.
It keys accounts by Anchras subject. The historical `workos_user_id` field
contains `anchras:<subject>`. Existing accounts with the same email require
explicit migration. Permissions come from RemoteKVM memberships and invites.
Anchras administrator roles do not confer RemoteKVM privileges.

A local session lasts up to 15 minutes. Sign in again after expiry. The server
does not retain Anchras refresh tokens. Only the configured provider callback
is active. Existing WorkOS installations can set `AUTH_PROVIDER=workos`.
