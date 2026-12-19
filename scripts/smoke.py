#!/usr/bin/env python3
"""Exercise a real macOS screen stream twice. No external accounts or saved tokens."""
import contextlib
import http.server
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import subprocess as sp
import threading
import time
from urllib.parse import parse_qs, urlencode, urlsplit
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[1]
HOST = "127.0.0.1"


def run(*args, **kwargs):
    return sp.check_output(args, text=True, **kwargs).strip()


@contextlib.contextmanager
def process(*args, **env):
    with sp.Popen(args, env={**os.environ, **env}) as child:
        try:
            yield child
        finally:
            child.send_signal(signal.SIGINT)
            try:
                child.wait(timeout=5)
            except sp.TimeoutExpired:
                child.kill()


@contextlib.contextmanager
def postgres():
    password = secrets.token_hex(24)
    pg = run("docker", "run", "--rm", "-d", "-p", f"{HOST}::5432",
             "--tmpfs", "/var/lib/postgresql/data", "-e", "POSTGRES_PASSWORD",
             "postgres:16-alpine", env={**os.environ, "POSTGRES_PASSWORD": password})
    try:
        port = run("docker", "port", pg, "5432/tcp").split(":")[-1]
        for _ in range(60):
            if sp.call(["docker", "exec", pg, "pg_isready", "-h", HOST, "-U", "postgres"],
                       stdout=sp.DEVNULL) == 0:
                yield f"postgres://postgres:{password}@{HOST}:{port}/postgres"
                return
            time.sleep(.25)
        raise TimeoutError("Postgres did not start")
    finally:
        run("docker", "stop", pg)


class Identity(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass  # Keep redirect state and authorization codes out of logs.

    def do_GET(self):
        if self.headers.get("X-Smoke-Auth") != self.server.key:
            return self.send_error(403)
        url = urlsplit(self.path)
        params = parse_qs(url.query)
        callback = self.server.callback
        if url.path != "/user_management/authorize" or params.get("redirect_uri") != [callback]:
            return self.send_error(400)
        query = urlencode({"code": self.server.code, "state": params["state"][0]})
        self.send_response(302)
        self.send_header("Location", f"{callback}?{query}")
        self.end_headers()

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path != "/user_management/authenticate" or data.get("code") != self.server.code:
            return self.send_error(403)
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"user":{"id":"local-smoke","email":"smoke@example.invalid"}}')


def request(url, jwt=None, body=None):
    req = Request(url, data=json.dumps(body).encode() if body else None)
    if jwt:
        req.add_header("Authorization", f"Bearer {jwt}")
    req.add_header("Content-Type", "application/json")
    with urlopen(req, timeout=5) as response:
        return json.load(response)


def main():
    os.chdir(ROOT)
    sp.run(["cargo", "build", "--locked", "--workspace", "--all-features"], check=True)
    sp.run(["cargo", "test", "--locked", "-p", "remotekvm-client", "--no-run"], check=True)
    target = Path(json.loads(run("cargo", "metadata", "--no-deps", "--format-version=1"))["target_directory"])
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        port = str(sock.getsockname()[1])
    base = f"http://{HOST}:{port}"
    with contextlib.ExitStack() as stack:
        db = stack.enter_context(postgres())
        mock = stack.enter_context(http.server.HTTPServer((HOST, 0), Identity))
        mock.callback = base + "/auth/workos/callback"
        mock.key = secrets.token_hex(24)
        mock.code = secrets.token_hex(24)
        threading.Thread(target=mock.serve_forever, daemon=True).start()
        stack.callback(mock.shutdown)
        server = stack.enter_context(process(
            target / "debug/remotekvm-server", BIND_IP=HOST, PORT=port, DATABASE_URL=db,
            PUBLIC_BASE_URL=base, WORKOS_API_BASE=f"http://{HOST}:{mock.server_port}",
            WORKOS_CLIENT_ID="local-smoke", WORKOS_API_KEY=secrets.token_hex(24),
            JWT_SECRET=secrets.token_hex(32), REDIS_URL="", STRIPE_SECRET_KEY="",
            STRIPE_WEBHOOK_SECRET="", RUST_LOG="warn"))
        for _ in range(80):
            if server.poll() is not None:
                raise RuntimeError("Coordination server exited")
            try:
                request(base + "/health")
                break
            except OSError:
                time.sleep(.125)
        else:
            raise TimeoutError("Server did not become healthy")
        jwt = request(mock.callback + "?code=" + mock.code)["token"]
        machine = request(base + "/api/machines", jwt,
                          {"name": "Smoke", "hostname": "localhost", "platform": "macos"})
        agent = stack.enter_context(process(
            target / "debug/remotekvm-agent", "--server-url", f"ws://{HOST}:{port}/agent",
            "--require-video", "--width", "1280", "--height", "720", "--fps", "30",
            RKVM_REGISTRATION_TOKEN=machine["registration_token"], RUST_LOG="remotekvm_agent=info"))
        for _ in range(80):
            if agent.poll() is not None:
                raise RuntimeError("Agent exited")
            if request(base + "/api/machines", jwt)["machines"][0]["online"]:
                break
            time.sleep(.125)
        else:
            raise TimeoutError("Agent did not register")
        sp.run(["cargo", "test", "--locked", "-p", "remotekvm-client", "live_",
                "--", "--ignored", "--nocapture"], check=True, timeout=100,
               env={**os.environ, "RKVM_SMOKE_SERVER": base, "RKVM_SMOKE_MACHINE": machine["id"],
                    "RKVM_SMOKE_AUTH": mock.key})
        sessions = request(base + "/api/sessions", jwt)["sessions"]
        if len(sessions) != 2 or any(s["status"] != "ended" for s in sessions):
            raise RuntimeError("Expected two cleanly ended sessions")


if __name__ == "__main__":
    main()
