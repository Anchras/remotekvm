"""Render RemoteKVM's private Anchras catalog entry using existing secret IDs."""
import argparse
import json
import subprocess
import uuid

POSTGRES = "docker.io/library/postgres:17-alpine@sha256:69bacad2d537e24ac7f3e54cf875c3f0c2e8a985a40db3f63d27ab777748cd67"


def anchras(*command):
    output = subprocess.check_output(["anchras", *command, "-o", "json"])
    return json.loads(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", required=True, help="Server image available on the target node")
    parser.add_argument("--version", required=True, help="Immutable release identifier")
    parser.add_argument("--project", required=True)
    args = parser.parse_args()
    callback = "https://remotekvm.anchras.com/auth/anchras/callback"
    clients = anchras("admin", "sign-in-clients", "list")["clients"]
    client, = [c for c in clients if c["name"] == "RemoteKVM" and not c["disabled"]
               and c["audience"] == "remotekvm-api" and c["redirect_uris"] == [callback]]
    secrets = anchras("secrets", "list", "--project", args.project)["secrets"]
    refs = {s["name"]: str(uuid.UUID(s["id"])) for s in secrets}
    server = {
        "image": args.image,
        "app_version": args.version,
        "restartPolicy": "always",
        "env": {
            "AUTH_PROVIDER": "anchras",
            "PUBLIC_BASE_URL": "https://remotekvm.anchras.com",
            "ANCHRAS_ISSUER": "https://platform.anchras.com/account",
            "ANCHRAS_CLIENT_ID": client["id"],
            "RUST_LOG": "info",
        },
        "secretEnv": {
            "DATABASE_URL": refs["remotekvm-database-url"],
            "JWT_SECRET": refs["remotekvm-jwt-secret"],
            "ANCHRAS_CLIENT_SECRET": refs["remotekvm-client-secret"],
        },
        "ports": [{"port": 8080, "protocol": "tcp", "expose": "tailnet"}],
        "readiness": {"kind": "http", "port": 8080, "path": "/health"},
        "components": [{
            "name": "db",
            "image": POSTGRES,
            "restartPolicy": "always",
            "env": {"POSTGRES_USER": "remotekvm", "POSTGRES_DB": "remotekvm"},
            "secretEnv": {"POSTGRES_PASSWORD": refs["remotekvm-db-password"]},
            "ports": [{"port": 5432, "protocol": "tcp", "expose": "cluster"}],
            "volumes": [{"name": "db", "sourceType": "ephemeral", "mountPath": "/var/lib/postgresql/data"}],
            "readiness": {"kind": "tcp", "port": 5432},
        }],
    }
    app = {
        "name": "RemoteKVM", "slug": "remotekvm", "category": "dev-tools",
        "description": "Remote desktop coordination, Anchras sign-in and WebRTC signaling.",
        "source_url": "https://github.com/Anchras/remotekvm", "license": "AGPL-3.0-or-later",
        "runtime": "container", "container": json.dumps(server),
        "config_schema": json.dumps({"type": "object", "properties": {}}),
        "versions": [{"version": args.version, "app_version": args.version, "is_default": True}],
        "min_resources": {"cpu_cores": 1, "memory_mb": 512, "disk_mb": 1024},
        "storage_requirements": [{
            "name": "db", "size_gib": "5", "access_modes": ["ReadWriteOnce"],
            "required": True, "on_delete": "retain", "backup_policy": "snapshot",
        }],
        "endpoint_hints": [{
            "name": "api", "label": "RemoteKVM", "protocol": "http", "port": 8080,
            "path": "/health", "exposure": "tailnet", "required": True,
        }],
    }
    print(json.dumps(app, indent=2))


if __name__ == "__main__":
    main()
