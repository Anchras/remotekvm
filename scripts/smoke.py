#!/usr/bin/env python3
"""Exercise a real macOS screen and sound stream twice. No external accounts or saved tokens."""
import base64
import contextlib
import hashlib
import http.client
import http.server
import json
import math
import os
from pathlib import Path
import secrets
import signal
import socket
import struct
import subprocess as sp
import tempfile
import threading
import time
import uuid
import wave
from urllib.parse import parse_qsl, urlencode, urlsplit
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


def write_tone(path):
    """Two minutes of a faint 1 kHz tone, which the client test listens for."""
    second = b"".join(struct.pack("<hh", value, value) for value in (
        round(328 * math.sin(math.tau * 1000 * i / 48000)) for i in range(48000)))
    with wave.open(str(path), "wb") as tone:
        tone.setnchannels(2)
        tone.setsampwidth(2)
        tone.setframerate(48000)
        tone.writeframes(second * 120)


def b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def number(n):
    return b64(n.to_bytes((n.bit_length() + 7) // 8, "big"))


class Identity(http.server.BaseHTTPRequestHandler):
    """Loopback Anchras test issuer with one-use codes and an ephemeral signing key."""
    def log_message(self, *_):
        pass

    def reply(self, body):
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(body).encode())

    def do_GET(self):
        url = urlsplit(self.path)
        mock = self.server
        if url.path == "/account/.well-known/openid-configuration":
            return self.reply({"issuer": mock.issuer, "authorization_endpoint": mock.base + "/authorize",
                               "token_endpoint": mock.issuer + "/token", "jwks_uri": mock.issuer + "/keys"})
        if url.path == "/account/keys":
            return self.reply({"keys": [{"kty": "RSA", "kid": "local", "alg": "RS256",
                                         "n": number(mock.modulus), "e": number(65537)}]})
        if url.path != "/authorize" or self.headers.get("X-Smoke-Auth") != mock.key:
            return self.send_error(403)
        params = dict(parse_qsl(url.query))
        if (params.get("redirect_uri") != mock.callback or params.get("client_id") != "local-smoke"
                or params.get("code_challenge_method") != "S256" or params.get("response_type") != "code"
                or not all(params.get(k) for k in ("nonce", "state", "code_challenge"))):
            return self.send_error(400)
        code = secrets.token_urlsafe(32)
        mock.codes[code] = params
        query = urlencode({"code": code, "state": params["state"], "iss": mock.issuer})
        self.send_response(302)
        self.send_header("Location", f"{mock.callback}?{query}")
        self.end_headers()

    def do_POST(self):
        mock = self.server
        data = dict(parse_qsl(self.rfile.read(int(self.headers["Content-Length"])).decode()))
        params = mock.codes.pop(data.get("code"), None)
        expected = base64.b64encode(f"local-smoke:{mock.secret}".encode()).decode()
        if (self.path != "/account/token" or not params or self.headers.get("Authorization") != "Basic " + expected
                or data.get("grant_type") != "authorization_code" or data.get("redirect_uri") != mock.callback
                or b64(hashlib.sha256(data["code_verifier"].encode()).digest()) != params["code_challenge"]):
            return self.send_error(403)
        now = int(time.time())
        claims = {"iss": mock.issuer, "aud": "local-smoke", "azp": "local-smoke", "sub": mock.subject,
                  "exp": now + 300, "iat": now, "email": "smoke@example.invalid", "email_verified": True,
                  "nonce": params["nonce"], **mock.overrides}
        header = {"alg": "RS256", "kid": "local"}
        message = ".".join(b64(json.dumps(v).encode()) for v in (header, claims)).encode()
        signature = sp.check_output(["openssl", "dgst", "-sha256", "-sign", mock.private], input=message)
        self.reply({"id_token": message.decode() + "." + b64(signature), "expires_in": 900})


def login(base, mock):
    """Exercise the redirects without following the final one to a real listener."""
    def get(url, headers=None, status=307):
        parts = urlsplit(url)
        assert parts.hostname == HOST
        conn = http.client.HTTPConnection(HOST, parts.port, timeout=15)
        try:
            conn.request("GET", parts.path + "?" + parts.query, headers=headers or {})
            response = conn.getresponse()
            assert response.status == status, (parts.path, response.status, status)
            return response.headers
        finally:
            conn.close()

    start = base + "/auth/login?" + urlencode({"redirect_uri": "http://127.0.0.1:12345/callback"})
    get(base + "/auth/login?redirect_uri=https://example.invalid/callback", status=400)
    get(base + "/auth/workos/callback?code=unused", status=404)
    for overrides in [{"nonce": "incorrect"}, {"aud": "other"}, {"email_verified": False}, {}]:
        mock.overrides = overrides
        init = get(start)
        cookie = {"Cookie": init["Set-Cookie"].split(";")[0]}
        callback = get(init["Location"], {"X-Smoke-Auth": mock.key}, 302)["Location"]
        get(callback, status=401)
        get(callback.replace("iss=", "iss=invalid"), cookie, 401)
        result = get(callback, cookie, 401 if overrides else 307)
        get(callback, cookie, 401)
    token = dict(parse_qsl(urlsplit(result["Location"]).query))["token"]
    assert request(base + "/api/me", token)["workos_user_id"] == "anchras:" + mock.subject
    print("Anchras sign-in, PKCE, identity checks and replay rejection passed", flush=True)
    return token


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
    sp.run(["cargo", "test", "--locked", "--workspace", "--all-features", "--bins", "--no-run"], check=True)
    target = Path(json.loads(run("cargo", "metadata", "--no-deps", "--format-version=1"))["target_directory"])
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        port = str(sock.getsockname()[1])
    base = f"http://{HOST}:{port}"
    with contextlib.ExitStack() as stack:
        db = stack.enter_context(postgres())
        mock = stack.enter_context(http.server.HTTPServer((HOST, 0), Identity))
        mock.base = f"http://{HOST}:{mock.server_port}"
        mock.issuer = mock.base + "/account"
        mock.callback = base + "/auth/anchras/callback"
        mock.secret = secrets.token_hex(24)
        scratch = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        mock.private = scratch / "issuer.pem"
        run("openssl", "genrsa", "-out", mock.private, "2048")
        mock.modulus = int(run("openssl", "rsa", "-in", mock.private, "-noout", "-modulus").split("=")[1], 16)
        mock.subject = str(uuid.uuid4())
        mock.codes = {}
        mock.key = secrets.token_hex(24)
        threading.Thread(target=mock.serve_forever, daemon=True).start()
        stack.callback(mock.shutdown)
        server = stack.enter_context(process(
            target / "debug/remotekvm-server", BIND_IP=HOST, PORT=port, DATABASE_URL=db,
            PUBLIC_BASE_URL=base, ANCHRAS_ISSUER=mock.issuer,
            AUTH_PROVIDER="anchras", ANCHRAS_CLIENT_ID="local-smoke", ANCHRAS_CLIENT_SECRET=mock.secret,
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
        jwt = login(base, mock)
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
        write_tone(scratch / "tone.wav")
        stack.enter_context(process("afplay", str(scratch / "tone.wav")))
        sp.run(["cargo", "test", "--locked", "--workspace", "--all-features", "--bins", "live_",
                "--", "--ignored", "--nocapture"], check=True, timeout=100,
               env={**os.environ, "RKVM_SMOKE_SERVER": base, "RKVM_SMOKE_MACHINE": machine["id"],
                    "RKVM_SMOKE_AUTH": mock.key})
        sessions = request(base + "/api/sessions", jwt)["sessions"]
        if len(sessions) != 2 or any(s["status"] != "ended" for s in sessions):
            raise RuntimeError("Expected two cleanly ended sessions")


if __name__ == "__main__":
    main()
