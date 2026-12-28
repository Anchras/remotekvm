"""Add the hourly database dump and its daily copy to a running RemoteKVM deployment.

An upgrade of a deployment never adds a container or a volume, so this is a container
of its own on the deployment's private network. What exists already is kept.
"""
import argparse
import pathlib

from catalog import POSTGRES, anchras

SCRIPT = pathlib.Path(__file__).with_name("backup.sh")


def container_command(args, node, volume, password):
    return [
        "container", "create", "--project", args.project, "--name", args.name,
        "--image", POSTGRES, "--placement", "host", "--placement-target-id", node,
        "--network", args.network, "--network-alias", "backup", "--network-reach", "legacy",
        "--restart-policy", "always", "--cpu-millis", "250", "--memory-mb", "256",
        "--env", "PGHOST=db", "--env", "PGUSER=remotekvm", "--env", "PGDATABASE=remotekvm",
        "--secret-env", f"PGPASSWORD={password}",
        "--volume", f"name=backups,type=node_volume,source={volume},path=/backups",
        "--port", "8081:cluster", "--readiness", "tcp:8081",
        "--command", "/bin/sh", "--arg=-c", f"--arg={SCRIPT.read_text()}",
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--project", required=True)
    parser.add_argument("--node", required=True, help="UUID of the instance that runs the database")
    parser.add_argument("--bucket", required=True, help="UUID of a bucket on another machine")
    parser.add_argument("--network", default="remotekvm", help="Release name of the deployment")
    parser.add_argument("--name", default="remotekvm-backup")
    args = parser.parse_args()

    containers = anchras("container", "list", "--project", args.project)["containers"]
    if any(c["name"] == args.name for c in containers):
        parser.error(f"container {args.name} exists; delete it first to replace it, its volume stays")
    secrets = anchras("secrets", "list", "--project", args.project)["secrets"]
    password, = [s["id"] for s in secrets if s["name"] == "remotekvm-db-password"]

    def volumes():
        listed = anchras("volumes", "list", "--node", args.node)
        return [v["id"] for v in listed["volumes"] if v["name"] == args.name and v["state"] != "failed"]

    if not volumes():
        anchras("volumes", "create", "--node", args.node, "--name", args.name, "--size", "5GiB")
    volume, = volumes()

    def plans():
        listed = anchras("backups", "plans", "--project", args.project)
        return [p for p in listed if p["name"] == args.name]

    if not plans():
        anchras("backups", "create", "--project", args.project, "--name", args.name,
                "--node-volume", volume, "--artifact-bucket-id", args.bucket)
    plan, = plans()
    if plan["status"] != "active" or plan["target"] != f"node_volume:{volume} -> bucket:{args.bucket}":
        parser.error(f"plan {plan['id']} is {plan['status']} and copies {plan['target']}; update or delete it first")
    # Last, so a refused plan can be put right and this run again.
    anchras(*container_command(args, args.node, volume, password))
    print(f"{args.name}: dumps every hour in volume {volume}, copied to bucket {args.bucket} every day.\n"
          f"The first copy is made in 24 hours. Make one now: anchras backups run {plan['id']} --wait")


if __name__ == "__main__":
    main()
