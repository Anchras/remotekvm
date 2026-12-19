// Node 22+. Uses the real Anchras browser flow and a temporary machine.
// No desktop capture, input or persistent local credentials.
import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";
import { execFile } from "node:child_process";
import { setTimeout as sleep } from "node:timers/promises";

const base = "https://remotekvm.anchras.com";

async function login() {
  const server = createServer();
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const callback = "http://127.0.0.1:" + server.address().port + "/callback";
  const start = base + "/auth/login?redirect_uri=" + encodeURIComponent(callback);
  const timeout = AbortSignal.timeout(600_000);
  try {
    console.log("Complete Anchras sign-in in your browser", start);
    if (process.platform === "darwin" && !process.argv.includes("--manual")) {
      execFile("open", [start]);
    }
    while (true) {
      const [req, res] = await once(server, "request", { signal: timeout });
      const url = new URL(req.url, callback);
      if (req.method !== "GET" || url.origin + url.pathname !== callback) {
        res.writeHead(404).end();
        continue;
      }
      const token = url.searchParams.get("token");
      res.writeHead(token ? 200 : 400, {
        "Content-Type": "text/html",
        "Cache-Control": "no-store",
        "Referrer-Policy": "no-referrer",
      });
      res.end("<script>history.replaceState(null,'','/callback')</script><h2>RemoteKVM</h2>" +
        (token ? "Sign-in complete. You can close this window." : "Sign-in failed."));
      assert.ok(token, "missing session token");
      return token;
    }
  } finally {
    server.close();
  }
}

async function socket(role, token) {
  const ws = new WebSocket(base.replace("https:", "wss:") + "/" + role + "?token=" + encodeURIComponent(token));
  await once(ws, "open", { signal: AbortSignal.timeout(10_000) });
  return ws;
}

async function exchange(from, to, message) {
  const response = once(to, "message", { signal: AbortSignal.timeout(10_000) });
  from.send(JSON.stringify(message));
  const [event] = await response;
  return JSON.parse(event.data);
}

async function run() {
  const health = await fetch(base + "/health");
  assert.equal((await health.json()).dependencies.database, "ok");
  assert.equal((await fetch(base + "/api/me")).status, 401);
  const token = await login();
  async function api(path, method = "GET", data) {
    const res = await fetch(base + "/api/" + path, {
      method, redirect: "error", signal: AbortSignal.timeout(12_000),
      headers: { Authorization: "Bearer " + token, "Content-Type": "application/json" },
      body: JSON.stringify(data),
    });
    assert.ok(res.ok, method + " " + path + " returned " + res.status);
    return res.json();
  }
  const user = await api("me");
  assert.match(user.workos_user_id, /^anchras:[0-9a-f-]{36}$/);
  await api("machines");
  console.log("Anchras identity and machine list verified");
  const machine = await api("machines", "POST", {
    name: "RemoteKVM signaling check", hostname: "smoke.invalid", platform: "test",
  });
  const path = "machines/" + machine.id;
  let agent;
  try {
    agent = await socket("agent", machine.registration_token);
    for (let pass = 1; pass <= 2; pass++) {
      const client = await socket("client", token);
      try {
        const { session_id } = await api(path + "/connect", "POST");
        const offer = await exchange(client, agent, {
          type: "connect_request", session_id, client_id: "", offer: "smoke-offer",
        });
        assert.ok(offer.session_id === session_id && offer.client_id === user.id && offer.offer === "smoke-offer");
        const reply = await exchange(agent, client, {
          type: "signaling_answer", session_id, answer: "smoke-answer",
        });
        assert.ok(reply.session_id === session_id && reply.answer === "smoke-answer" && reply.status === "accepted");
        client.close();
        for (let i = 0; i < 20; i++) {
          const { sessions } = await api("sessions");
          if (sessions.some(s => s.id === session_id && s.status === "ended")) break;
          if (i === 19) throw new Error("session did not end");
          await sleep(250);
        }
        console.log("WSS offer, answer and session closure verified", pass);
      } finally {
        client.close();
      }
    }
  } finally {
    agent?.close();
    await api(path, "DELETE");
    assert.ok(!(await api("machines")).machines.some(m => m.id === machine.id));
    console.log("Removed temporary machine");
  }
}

run().catch(error => {
  // Avoid printing URLs, request objects or tokens.
  console.error(error instanceof assert.AssertionError ? error.message : error.name);
  process.exitCode = 1;
});
