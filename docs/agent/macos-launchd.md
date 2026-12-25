# macOS launchd Agent

RemoteKVM runs as a per-user LaunchAgent on macOS. ScreenCaptureKit and
CGEvent input injection both depend on the logged-in user session and its
privacy permissions, so a system LaunchDaemon cannot do this work. The agent
therefore runs only while that user is logged in.

## Build

Building needs libopus and pkg-config (Homebrew packages `opus` and `pkgconf`).
Without them, the build compiles Opus itself and needs CMake. With CMake 4 or
newer, set `CMAKE_POLICY_VERSION_MINIMUM=3.5` for that.

```sh
cargo build -p remotekvm-agent --release --features macos_v0
```

Without `macos_v0`, the agent still connects to the SaaS server and handles the
control channel, but it sends no picture and no sound. Sound needs macOS 13 or
newer.

## Install

```sh
packaging/macos/agent.sh install --server-url wss://api.example.com/agent
```

The script asks for the machine's registration token, or takes it from
`RKVM_REGISTRATION_TOKEN`. It needs no `sudo`, starts the agent at once and at
every login, and puts these files in your home folder:

| File | Holds |
| --- | --- |
| `~/Library/Application Support/io.remotekvm.agent/remotekvm-agent` | The program |
| `~/Library/Application Support/io.remotekvm.agent/registration-token` | The token, readable only by you |
| `~/Library/LaunchAgents/io.remotekvm.agent.plist` | The launchd job |
| `~/Library/Logs/io.remotekvm.agent.log` | The log |

Then allow the program to capture and control the Mac, as described below.

To update the agent, build it and run `install` again. The token is kept unless
you give a new one. For another server, the script asks for that server's token. The size, frame rate and bitrate are in
[the job's template](../../packaging/macos/io.remotekvm.agent.plist.template).

```sh
packaging/macos/agent.sh status
packaging/macos/agent.sh restart
packaging/macos/agent.sh uninstall
```

`uninstall` stops the agent and removes the four files. It does not remove the
machine from your account.

The agent reconnects by itself when the server restarts or the network drops,
waiting up to a minute between attempts. It exits when another agent connects
with the same token, and launchd does not restart it in that case. When it
fails, for example because the server refuses the token, launchd starts it again
after 30 seconds. launchd does not limit the size of the log.

## Permissions

In System Settings > Privacy & Security, allow `remotekvm-agent` under:

- **Screen & System Audio Recording**, for the picture and the sound.
- **Accessibility**, for the mouse and keyboard.

If it is not in a list, add it with the plus button. Press Command-Shift-G in
the file window to enter the path from the table above. Run
`packaging/macos/agent.sh restart` afterwards.

Without Screen Recording, a session has no picture and no sound, and the log
says so. Pass `--require-video` or set `RKVM_REQUIRE_VIDEO=true` in tests to make
such a session fail instead.

macOS ties these permissions to the program's code signature. A locally built
agent has no lasting one, so macOS can ask again after every update. For
packages meant for others, sign and notarize the program first.
