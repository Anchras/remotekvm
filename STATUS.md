# RemoteKVM status

Updated 2026-12-19.

The native client and agent complete a local macOS desktop session through
the coordination server. The Windows builds and the Linux server image also
compile. Windows hardware, cross-machine networking and production services
still need live verification.

## Reproduce the local session

On a Mac with a display, Screen Recording permission, stable Rust 1.94 or newer,
Python 3, Docker and libopus (Homebrew package `opus`), run from the repository root

```sh
python3 scripts/smoke.py
```

The script builds the workspace with macOS capture enabled. It starts a
temporary PostgreSQL 16 container, a loopback WorkOS substitute, the real
server and a registered agent. It exercises the native client's OAuth callback,
machine discovery, WebSocket signaling and WebRTC connection twice. Each session
must receive a host-info reply, decode H.264 and render a frame offscreen with
egui and wgpu. The server must report both sessions ended.

The test streams the current screen locally. It saves no frames or login tokens
and sends no OS input. A separate WebRTC connection carries a silent Opus packet
to the client decoder and an in-memory sink. The script stops its processes and
removes its database on exit.

## Verification

| Area | Observed locally | Still to check |
| --- | --- | --- |
| Video | ScreenCaptureKit → VideoToolbox H.264 → WebRTC → native macOS decoder → 1280×720 frame and offscreen render on both connections | Interactive desktop use, sustained frame rate and latency across machines |
| Input | DataChannel input delivery through the signaling server and pointer coordinate mapping tests | OS event injection with Accessibility permission on macOS and SendInput on Windows |
| Audio | Opus over WebRTC decoded to 48 kHz stereo PCM | Windows WASAPI capture through audible playback. The Mac agent currently sends video only |
| Windows | x86-64 GNU client and agent cross-builds, including a release agent | DXGI, NVENC, Media Foundation, service and interactive session behavior on Windows |
| Server | PostgreSQL integration tests, tenant isolation, mock WorkOS and Stripe, Linux container migrations and database health check | Hosted sign-in, billing, TLS endpoint and two-machine connectivity over Tailscale |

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

For normal use, configure the [server environment](apps/server/.env.example)
and register a machine. Set `RKVM_SERVER_URL` on the client to the HTTP(S)
base URL. Supply the agent's registration token through `RKVM_REGISTRATION_TOKEN`
and set `--server-url` to the corresponding WebSocket endpoint ending in
`/agent`. Build the Mac agent with `--features macos_v0` and use
`--require-video` to fail a session if capture cannot start.

See the [deployment guide](docs/deploy/production.md) for the hosted setup.
The signaling relay currently keeps sockets in one process. Peers need direct
network reachability, such as a shared tailnet.
