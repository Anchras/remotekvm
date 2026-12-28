# RemoteKVM on Anchras

[RemoteKVM](https://remotekvm.anchras.com/health) runs as a
[private catalog application](https://platform.anchras.com/catalog/customer/remotekvm)
in the project `infrastructure` of the organization `adant-io`. It moved there
from the Anchras organization on 28 December 2026. Its deployment runs the
coordination server and PostgreSQL 17 together on a target Anchras node.
Anchras manages both containers, their private network, secret bindings and a
retained 5 GiB volume for PostgreSQL. There is one server replica. Restarts
interrupt active connections and discard pending sign-ins. On startup the
server marks machines offline and ends sessions left open by the previous run,
unless Redis is configured for several instances.

The existing Anchras HTTPS front proxies the public hostname to the server's
private tailnet service over the encrypted network. PostgreSQL has no public
route. The [site fragment](../../deploy/anchras/remotekvm.caddy) reads the
upstream `host:port` from `REMOTEKVM_UPSTREAM` (defaulting to
`127.0.0.1:8080`). Point `REMOTEKVM_UPSTREAM` at the container's assigned
service hostname and recheck that value after replacement. Keep callback and
WebSocket query strings out of logs.

## Inspect the deployment

```sh
export ANCHRAS_HOME=$HOME/.anchras-adant-io ANCHRAS_PROFILE=adant-io ANCHRAS_PROJECT=infrastructure
anchras whoami -o json
anchras catalog customer show remotekvm -o json
anchras deploy list --app remotekvm
anchras deploy get <deployment-id> -o json
anchras container get --id <container-id> -o json
```

The container readiness check requests `/health` on port 8080. The deployment
check requests the private HTTPS origin at `/`. Both paths query PostgreSQL
and return HTTP 503 when the database is unavailable. PostgreSQL also has
its own TCP check on port 5432.

```sh
deployment=<deployment-id>
anchras deploy check "$deployment" -o json
```

Look for `reachable: true`, status 200 and a healthy database in the body.
If the checker reports no accepted tailnet route with status 0, compare
`probe_instance_id` with the hosting instance. Anchras 1.0.1 runs the
check on that host, which may have no route to its own Service. Verify
the recorded endpoint from a second device on the tailnet and check the
public URL separately.

```sh
origin=$(anchras deploy get "$deployment" -o json |
  python3 -c 'import json,sys; print(json.load(sys.stdin)["deployment"]["endpoint_url"])')
curl -fsS "$origin/"
curl -fsS https://remotekvm.anchras.com/health
```

## Secrets and account registration

Use a platform operator signed in by passkey to verify
`anchras admin sign-in-clients list`. The existing RemoteKVM client has audience
`remotekvm-api` and exactly one redirect URI,
`https://remotekvm.anchras.com/auth/anchras/callback`. The issuer is
`https://platform.anchras.com/account`. Keep the same registration for upgrades.

The catalog stores secret IDs. Populate these project secrets from your
secrets manager using `anchras secrets create --value-stdin`. Never include
the values in source, build contexts, command arguments or deployment output.

| Anchras secret | Value |
|---|---|
| `remotekvm-client-secret` | `client-secret` password |
| `remotekvm-jwt-secret` | `jwt-secret` password |
| `remotekvm-db-password` | `db-password` password |
| `remotekvm-database-url` | PostgreSQL URI for user and database `remotekvm` on `db:5432` with that same hex password and `sslmode=disable` |

Changing the initialization password alone does not rotate a running
PostgreSQL role. Back up the database and verify restoration before upgrades.

## Build and validate

The current worker has Docker and lacks the source-staging builder. From a
clean checkout, use Anchras exec to send only the committed build inputs to
the target machine. The build helper verifies the archive and builds a local
image tagged with the full commit hash. The initial deployment used the
short tag `400ab10`. Keep placement on the node holding the image and volume.

```sh
set -eu
version=$(git rev-parse HEAD)
python3 deploy/anchras/build.py --node <node>
app=$(mktemp -d)/remotekvm.json
python3 deploy/anchras/catalog.py --project infrastructure --version "$version" \
  --image "localhost/remotekvm-server:$version" > "$app"
anchras catalog customer validate --file "$app"
```

For updates, review the rendered definition against the existing entry,
update the private catalog entry and upgrade the existing deployment. Keep
the previous image and check schema compatibility before rolling back.
For a first installation only, run

```sh
anchras catalog customer create --file "$app"
anchras deploy remotekvm --instance <node> --runtime container --release remotekvm
```

Set `REMOTEKVM_UPSTREAM` for the Caddy fragment to the new container's
private service `host:port`, and validate the full Caddy configuration before
reloading the HTTPS front. If migrating from an older Compose installation,
keep it stopped and never run both installations as writers or direct traffic
to an old copy without synchronizing data.

## Back up the database

A separate container, `remotekvm-backup`, writes a finished dump to its own
volume every hour, reads it back and keeps the newest 48. Anchras copies that
volume to a bucket on another machine every day and keeps each copy for 30
days. The volume of the running database is never copied.

It is not part of the catalog entry. An upgrade changes only the containers a
deployment already has, so a new one in the entry would be left out without a
message. Add it once per deployment, after the first installation:

```sh
anchras buckets create --node <other-node> --name remotekvm-backups --versioned=false
python3 deploy/anchras/backup.py --project infrastructure \
  --node <instance-uuid> --bucket <bucket-uuid>
```

It prints the command for the first copy, which otherwise waits 24 hours. Run
it once the log of the container says `done`.

The container is ready while its newest dump is less than three hours old. To
see what it did and what was copied:

```sh
anchras container list
anchras container logs <container-id>
anchras backups plans
anchras backups runs --plan-id <plan-id>
```

The dumps and the bucket are not encrypted. They hold accounts, machines and
token hashes, so keep both on machines you control.

To install a new `backup.sh`, delete the container and run `backup.py` again.
The volume, its dumps and the plan stay.

### Restore

The dumps are in `/backups` of the backup container. Without them, first put
back a copy from the bucket in an empty volume, on any machine:

```sh
anchras volumes create --node <node> --name remotekvm-restored --size 5GiB
anchras backups restore <run-id> --mode restore --target-kind node-volume \
  --node-volume remotekvm-restored --node <node>
```

Restore a dump beside the current database, then swap the names. The server
always opens the one called `remotekvm`. Stop its container first
(`docker stop` on the machine) and start it again afterwards. The commands run
in the backup container, which already has the address and the password
(`docker exec -it anchras-remotekvm-backup sh`):

```sh
psql -d postgres -c 'CREATE DATABASE restored TEMPLATE template0'
pg_restore --exit-on-error --single-transaction -d restored /backups/remotekvm-<time>.dump
psql -d postgres -c 'ALTER DATABASE remotekvm RENAME TO remotekvm_before' \
  -c 'ALTER DATABASE restored RENAME TO remotekvm'
```

`deploy/anchras/backup_test.sh` does a dump, a restore and a comparison with
throwaway containers. CI runs it on every change.

## Verify

1. Check public `GET /health` for HTTP 200 and `dependencies.database = ok`.
   Confirm unauthenticated `GET /api/me` returns 401.
2. Launch the desktop client and choose **Continue with Anchras**. Confirm
   browser sign-in returns to the loopback listener and **My Machines**
   shows the correct account. Reopen the app before the session expires.
3. Run `node scripts/hosted-smoke.mjs` with Node 22 or newer and complete
   Anchras sign-in in the browser on the same machine. The script registers
   one temporary machine, relays two simulated offers and answers over WSS,
   checks session teardown and removes the machine.
4. For real media, register an agent with its own registration token and
   `--server-url wss://remotekvm.anchras.com/agent`. For an isolated local
   exercise see [STATUS.md](../../STATUS.md).

## Identity and session scope

RemoteKVM checks issuer, audience, signature, nonce and verified email.
The historical `workos_user_id` field contains `anchras:<subject>`.
Existing accounts with the same email require explicit migration. Permissions
come from RemoteKVM memberships and invites. Anchras administrator roles do
not confer RemoteKVM privileges.

A local session lasts up to 15 minutes. Sign in again after expiry. The server
does not retain Anchras refresh tokens. Only the configured provider callback
is active. Existing WorkOS installations can set `AUTH_PROVIDER=workos`.
