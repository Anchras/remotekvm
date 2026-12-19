"""Build the committed server image on the Anchras node that will run it."""
import argparse
import gzip
import hashlib
import pathlib
import secrets
import subprocess

ROOT = pathlib.Path(__file__).resolve().parents[2]
INPUTS = [
    ".dockerignore", "Cargo.toml", "Cargo.lock", "apps/client/Cargo.toml",
    "apps/agent/Cargo.toml", "apps/server/Cargo.toml", "apps/server/Dockerfile",
    "apps/server/src", "apps/server/migrations", "crates/protocol/Cargo.toml",
    "crates/protocol/src", "crates/transport/Cargo.toml", "crates/transport/src",
]


def build_context(commit):
    archive = subprocess.check_output(["git", "archive", commit, *INPUTS], cwd=ROOT)
    return gzip.compress(archive, mtime=0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--node", required=True, help="Anchras instance name or UUID")
    args = parser.parse_args()
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    image = f"localhost/remotekvm-server:{commit}"
    context = build_context(commit)
    digest = hashlib.sha256(context).hexdigest()
    directory = "/tmp/remotekvm-" + secrets.token_hex(16)

    def remote(command, payload=None):
        cmd = ["anchras", "exec", "start", "instance", args.node, "--timeout", "20m", "--follow"]
        if payload is not None:
            cmd.extend(["--stdin-file", "-"])
        subprocess.run([*cmd, "--", "sh", "-ec", command], input=payload, check=True)

    # This node supports the Docker runtime but lacks Anchras source staging.
    # An exec job accepts at most 64 KiB including its arguments.
    remote(f"mkdir -m 700 {directory}")
    try:
        for i in range(0, len(context), 48000):
            remote(f"cat >> {directory}/context.tar.gz", context[i:i + 48000])
        remote(f"cd {directory}; echo '{digest}  context.tar.gz' | sha256sum -c -; "
               f"DOCKER_BUILDKIT=0 docker build -t {image} -f apps/server/Dockerfile - < context.tar.gz")
    finally:
        remote(f"cd {directory}; if test -f context.tar.gz; then unlink context.tar.gz; fi; "
               f"rmdir {directory}")
    print(image)


if __name__ == "__main__":
    main()
