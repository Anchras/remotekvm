# RemoteKVM status

Updated 2026-12-19.

The [hosted coordination server](https://remotekvm.anchras.com/health)
runs on Anchras with private PostgreSQL and Anchras account sign-in. The
desktop client defaults to this origin. Start a registered agent with
`--server-url wss://remotekvm.anchras.com/agent` and supply its token via
`RKVM_REGISTRATION_TOKEN`. See [production operations](docs/deploy/production.md).

The production check used a passkey-authenticated session with the Anchras
product authorization API. It verified the hosted callback, loopback return,
profile, machine list and two secure WebSocket signaling sessions with a
temporary simulated agent. The local macOS check covers actual video and
the native client with a test issuer. A full interactive browser login on
the hosted client and a desktop session between two machines remain to be tested.

## Reproduce the local session

On a Mac with a display, Screen Recording permission, stable Rust 1.94 or newer,
Python 3, OpenSSL, Docker and libopus (Homebrew package `opus`), run from the repository root

```sh
python3 scripts/smoke.py
```

The script builds the workspace with macOS capture enabled. It starts a
temporary PostgreSQL 16 container, a local Anchras OpenID Connect test issuer, the real
server and a registered agent. It exercises the native client's OAuth callback,
machine discovery, WebSocket signaling and WebRTC connection twice. Each session
must receive a host-info reply, decode H.264 and render a frame offscreen with
egui and wgpu. The server must report both sessions ended.

The test streams the current screen locally. It saves no frames or login tokens
and sends no OS input. A separate WebRTC connection carries a silent Opus packet
to the client decoder and an in-memory sink. The script stops its processes and
removes its database on exit.

## Verification

| Area | Verified | Still to check |
| --- | --- | --- |
| Video | ScreenCaptureKit → VideoToolbox H.264 → WebRTC → native macOS decoder → 1280×720 frame and offscreen render on both connections | Interactive desktop use, sustained frame rate and latency across machines |
| Input | DataChannel input delivery through the signaling server and pointer coordinate mapping tests | OS event injection with Accessibility permission on macOS and SendInput on Windows |
| Audio | Opus over WebRTC decoded to 48 kHz stereo PCM | Windows WASAPI capture through audible playback. The Mac agent currently sends video only |
| Windows | x86-64 GNU client and agent cross-builds, including a release agent | DXGI, NVENC, Media Foundation, service and interactive session behavior on Windows |
| Server | IPv4 and IPv6 HTTPS, Anchras sign-in and WSS relay, tenant isolation, PostgreSQL migrations, local WorkOS and Stripe tests | Interactive sign-in, production billing and two-machine connectivity over Tailscale |

## Development checks

Point `DATABASE_URL` at a disposable PostgreSQL database for the integration
suite. The two ignored client tests run through the smoke script above.
The macOS capture test needs a display and Screen Recording access.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-features --all-targets -- -D warnings
cargo test --locked --workspace --all-features
docker build -f apps/server/Dockerfile -t remotekvm-server:local .
```

For self-hosting, configure the [server environment](apps/server/.env.example)
and register a machine. Set `RKVM_SERVER_URL` on the client to the HTTP(S)
base URL. Supply the agent's registration token through `RKVM_REGISTRATION_TOKEN`
and set `--server-url` to the corresponding WebSocket endpoint ending in
`/agent`. Build the Mac agent with `--features macos_v0` and use
`--require-video` to fail a session if capture cannot start.

See the [Anchras deployment guide](docs/deploy/production.md) for the hosted setup.
The signaling relay currently keeps sockets in one process. Peers need direct
network reachability, such as a shared tailnet.
