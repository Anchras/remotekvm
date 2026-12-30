// remotekvm-agent
//
// Connects to the SaaS coordination server, accepts client connection requests,
// and establishes a WebRTC session per connection. The control DataChannel
// carries input events (client → host), which are injected into the OS.
//
// Platform support:
//   - macOS: signaling + control channel + input injection work today; with
//     `--features macos_v0`, ScreenCaptureKit captures the screen and the
//     system audio, sent as H.264 and Opus on the advertised WebRTC tracks.
//   - Windows: DXGI capture, NVENC with a Media Foundation H.264 fallback,
//     WASAPI audio, and SendInput are wired into the WebRTC session.

use anyhow::{Context, Result};
use clap::Parser;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

use remotekvm_protocol::ChannelMessage;
use remotekvm_transport::PeerSession;
#[cfg(any(target_os = "windows", all(target_os = "macos", feature = "macos_v0")))]
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

#[cfg(target_os = "windows")]
mod windows;

#[cfg(any(target_os = "windows", all(target_os = "macos", feature = "macos_v0")))]
mod audio;

#[cfg(any(windows, test))]
mod codec;

#[cfg(all(target_os = "macos", feature = "macos_v0"))]
mod macos;

mod input;
mod reconnect;
mod server_client;
mod signaling;

#[derive(Parser, Debug, Clone)]
#[command(version)]
struct Args {
    /// Server WebSocket URL.
    #[arg(long, default_value = "ws://localhost:8080/agent")]
    server_url: String,
    /// Registration token for this machine.
    #[arg(long, env = "RKVM_REGISTRATION_TOKEN")]
    token: Option<String>,
    /// File holding the registration token, used when no token is given.
    #[arg(long, env = "RKVM_REGISTRATION_TOKEN_FILE")]
    token_file: Option<std::path::PathBuf>,
    /// Run as a Windows service.
    #[arg(long)]
    service: bool,
    /// Capture width in pixels.
    #[arg(long, default_value_t = 1920)]
    width: u32,
    /// Capture height in pixels.
    #[arg(long, default_value_t = 1080)]
    height: u32,
    /// Capture framerate cap.
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// Target bitrate, kbps.
    #[arg(long, default_value_t = 20_000)]
    bitrate_kbps: u32,
    /// Fail a session when the platform video pipeline cannot start.
    #[arg(long, env = "RKVM_REQUIRE_VIDEO", default_value_t = false)]
    require_video: bool,
}

impl Args {
    fn registration_token(&self) -> Result<String> {
        if let Some(token) = &self.token {
            return Ok(token.clone());
        }
        let path = self.token_file.as_ref().context(
            "Registration token required (--token-file, --token or RKVM_REGISTRATION_TOKEN)",
        )?;
        let token = std::fs::read_to_string(path)
            .with_context(|| format!("read the registration token from {}", path.display()))?;
        let token = token.trim();
        anyhow::ensure!(!token.is_empty(), "{} is empty", path.display());
        Ok(token.to_owned())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // Media Foundation can run on any Tokio worker. Hold an implicit MTA
    // for the process without changing the GUI thread's apartment model.
    #[cfg(windows)]
    let _mta = unsafe {
        ::windows::core::Owned::new(::windows::Win32::System::Com::CoIncrementMTAUsage()?)
    };

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,remotekvm_agent=debug".into()),
        )
        .init();

    let args = Args::parse();

    #[cfg(target_os = "windows")]
    {
        if args.service {
            let token = args.registration_token()?;
            return windows::service::run_service(windows::service::ServiceConfig::new(
                args.server_url.clone(),
                token,
            ))
            .await;
        }
    }

    run_standalone(args).await
}

/// Stay connected to the server and run a session per inbound connection
/// request. Returns when interrupted or when another agent takes over.
async fn run_standalone(args: Args) -> Result<()> {
    tracing::info!(
        server_url = %args.server_url,
        width = args.width,
        height = args.height,
        fps = args.fps,
        bitrate_kbps = args.bitrate_kbps,
        "agent starting"
    );

    let token = args.registration_token()?;

    let mut backoff = reconnect::Backoff::default();
    let mut has_connected = false;
    let mut stop_sessions = watch::Sender::new(());

    loop {
        let connecting = server_client::ServerClient::connect(
            &args.server_url,
            &token,
            server_client::PING_INTERVAL,
        );
        let Some(connected) = unless_interrupted(connecting).await else {
            return Ok(());
        };
        match connected {
            Ok((server, events)) => {
                tracing::info!("connected to SaaS server");
                has_connected = true;
                let since = std::time::Instant::now();
                let server = Arc::new(server);
                let serving = serve(&server, events, &args, &stop_sessions);
                match unless_interrupted(serving).await {
                    Some(Ended::Lost) => {}
                    Some(Ended::Replaced) => {
                        tracing::warn!("another agent took over this machine; exiting");
                        return Ok(());
                    }
                    Some(Ended::Revoked) => {
                        tracing::error!(
                            "agent token revoked or machine deleted; terminating active sessions"
                        );
                        drop(stop_sessions);
                        return Ok(());
                    }
                    None => {
                        server.close().await;
                        return Ok(());
                    }
                }
                backoff.connection_lasted(since.elapsed());
            }
            Err(error) if server_client::is_refused(&error) => {
                if !has_connected {
                    return Err(error.context("the server refused this registration token"));
                }
                // The token was rotated or the machine deleted. The server also
                // refuses tokens while its database is down, so keep trying.
                tracing::error!("the server refused this registration token; ending sessions");
                stop_sessions = watch::Sender::new(());
            }
            Err(error) => tracing::warn!(error = format!("{error:#}"), "cannot reach the server"),
        }
        let delay = backoff.next_delay();
        tracing::info!(?delay, "reconnecting");
        if unless_interrupted(tokio::time::sleep(delay))
            .await
            .is_none()
        {
            return Ok(());
        }
    }
}

/// Run `task` to its end, or return `None` when asked to stop.
async fn unless_interrupted<T>(task: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::select! {
        output = task => Some(output),
        _ = stop_signal() => {
            tracing::info!("stop signal received, shutting down");
            None
        }
    }
}

/// Wait for Ctrl+C, or for the SIGTERM that launchd stops a job with.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

enum Ended {
    Lost,
    Replaced,
    Revoked,
}

/// Handle server events until the connection ends. Sessions run directly
/// between the peers, so they carry on without it.
async fn serve(
    server: &Arc<server_client::ServerClient>,
    mut events: tokio::sync::mpsc::UnboundedReceiver<server_client::ServerEvent>,
    args: &Args,
    stop_sessions: &watch::Sender<()>,
) -> Ended {
    while let Some(event) = events.recv().await {
        let request = match event {
            server_client::ServerEvent::Connect(request) => request,
            server_client::ServerEvent::Replaced => return Ended::Replaced,
            server_client::ServerEvent::Revoked => return Ended::Revoked,
        };
        tracing::info!(session_id = %request.session_id, "connection request received");
        let server = Arc::clone(server);
        let args = args.clone();
        let stop = stop_sessions.subscribe();
        tokio::spawn(async move {
            let session_id = request.session_id.clone();
            if let Err(e) = run_session(server, request, args, stop).await {
                tracing::error!(error = %e, %session_id, "session failed");
            }
        });
    }
    tracing::warn!("server connection closed");
    Ended::Lost
}

/// Establish a WebRTC session for one connection request and inject the input
/// events that arrive over the control channel. Ends early when the sender
/// behind `stop` is dropped.
async fn run_session(
    server: Arc<server_client::ServerClient>,
    request: signaling::ConnectionRequest,
    args: Args,
    mut stop: watch::Receiver<()>,
) -> Result<()> {
    tracing::info!(session_id = %request.session_id, "starting session");

    #[cfg(not(any(target_os = "windows", all(target_os = "macos", feature = "macos_v0"))))]
    if args.require_video {
        anyhow::bail!("video pipeline is not available in this build");
    }

    let session = PeerSession::answerer().await?;
    let control_state = signaling::AgentControlState::new(args.bitrate_kbps);
    let host_video = signaling::HostVideoConfig {
        display_width: args.width,
        display_height: args.height,
        refresh_hz: args.fps,
        bitrate_kbps: args.bitrate_kbps,
    };
    // Advertise tracks before answering but wait for DTLS/SCTP before
    // capturing. Otherwise WebRTC silently drops the initial SPS/PPS and IDR.
    #[cfg(any(target_os = "windows", all(target_os = "macos", feature = "macos_v0")))]
    let video_track = add_video_track(&session).await?;
    #[cfg(any(target_os = "windows", all(target_os = "macos", feature = "macos_v0")))]
    let audio_track = session.add_opus_track().await?;
    session.accept_offer(&request.offer).await?;

    // Non-trickle: the answer embeds our ICE candidates, matching the offer the
    // client sends. (The server relay also supports trickle ICE messages.)
    let answer = session.wait_ice_gathering().await?;
    server.send_answer(&request.session_id, &answer)?;
    // The session outlives this server connection, so do not hold on to it.
    drop(server);

    if let Err(error) = session.wait_channel_open(Duration::from_secs(20)).await {
        session.close().await?;
        return Err(error);
    }

    #[cfg(target_os = "windows")]
    let started = start_platform_video(video_track, &args).await;
    // ScreenCaptureKit delivers the system audio on the same stream.
    #[cfg(all(target_os = "macos", feature = "macos_v0"))]
    let started = start_platform_video(video_track, audio_track, &args).await;
    #[cfg(any(target_os = "windows", all(target_os = "macos", feature = "macos_v0")))]
    let video_pipeline = match started {
        Ok(pipeline) => pipeline,
        Err(error) => {
            session.close().await?;
            return Err(error);
        }
    };
    #[cfg(target_os = "windows")]
    let audio_pipeline = start_platform_audio(audio_track).await?;

    let mut injector = input::InputInjector::new(args.width, args.height);

    let mut result = Ok(());
    loop {
        let msg = tokio::select! {
            msg = session.recv() => msg,
            _ = stop.changed() => None,
        };
        let Some(msg) = msg else { break };
        match msg {
            ChannelMessage::Input(event) => injector.inject(event),
            ChannelMessage::Control(ctrl) => {
                result =
                    signaling::handle_agent_control(&session, &control_state, &host_video, ctrl)
                        .await;
                if result.is_err() {
                    break;
                }
                #[cfg(all(target_os = "macos", feature = "macos_v0"))]
                if let Some(pipeline) = &video_pipeline {
                    if control_state.take_keyframe_request() {
                        pipeline.request_keyframe();
                    }
                }
                #[cfg(target_os = "windows")]
                if let Some(video_pipeline) = &video_pipeline {
                    if let Err(error) = video_pipeline.apply_control_state(&control_state) {
                        tracing::warn!(%error, "failed to apply video control state");
                    }
                }
            }
        }
    }

    #[cfg(all(target_os = "macos", feature = "macos_v0"))]
    if let Some(video_pipeline) = video_pipeline {
        if let Err(e) = video_pipeline.stop().await {
            tracing::warn!(error = %e, "failed to stop macOS video pipeline cleanly");
        }
    }

    #[cfg(target_os = "windows")]
    if let Some(video_pipeline) = video_pipeline {
        video_pipeline.stop().await;
    }

    #[cfg(target_os = "windows")]
    if let Some(audio_pipeline) = audio_pipeline {
        audio_pipeline.stop().await;
    }

    session.close().await?;
    tracing::info!(session_id = %request.session_id, "session ended");
    result
}

#[cfg(any(target_os = "windows", all(target_os = "macos", feature = "macos_v0")))]
async fn add_video_track(session: &PeerSession) -> Result<Arc<TrackLocalStaticSample>> {
    use webrtc::api::media_engine::MIME_TYPE_H264;
    use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
    use webrtc::rtp_transceiver::{RTCPFeedback, TYPE_RTCP_FB_NACK};

    use webrtc::track::track_local::TrackLocal;
    let track = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                .to_owned(),
            rtcp_feedback: vec![RTCPFeedback {
                typ: TYPE_RTCP_FB_NACK.to_owned(),
                parameter: "pli".to_owned(),
            }],
        },
        "video".to_owned(),
        "remotekvm".to_owned(),
    ));

    let sender = session
        .peer_connection()
        .add_track(Arc::clone(&track) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .context("add WebRTC H.264 video track")?;

    tokio::spawn(async move { while sender.read_rtcp().await.is_ok() {} });
    Ok(track)
}

#[cfg(all(target_os = "macos", feature = "macos_v0"))]
async fn start_platform_video(
    track: Arc<TrackLocalStaticSample>,
    audio_track: Arc<TrackLocalStaticSample>,
    args: &Args,
) -> Result<Option<macos::VideoPipeline>> {
    let config = macos::VideoConfig {
        width: args.width,
        height: args.height,
        fps: args.fps,
        bitrate_kbps: args.bitrate_kbps,
    };

    match macos::VideoPipeline::start(track, audio_track, config).await {
        Ok(pipeline) => Ok(Some(pipeline)),
        Err(e) if args.require_video => Err(e),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "macOS video pipeline unavailable; continuing control-only"
            );
            Ok(None)
        }
    }
}

#[cfg(target_os = "windows")]
async fn start_platform_video(
    track: Arc<TrackLocalStaticSample>,
    args: &Args,
) -> Result<Option<windows::VideoPipeline>> {
    let config = windows::VideoConfig {
        width: args.width,
        height: args.height,
        fps: args.fps,
        bitrate_kbps: args.bitrate_kbps,
    };

    match windows::VideoPipeline::start(track, config).await {
        Ok(pipeline) => Ok(pipeline),
        Err(e) if args.require_video => Err(e),
        Err(error) => {
            tracing::warn!(%error, "Windows video pipeline unavailable; continuing without video");
            Ok(None)
        }
    }
}

#[cfg(target_os = "windows")]
async fn start_platform_audio(
    track: Arc<TrackLocalStaticSample>,
) -> Result<Option<windows::audio::AudioPipeline>> {
    match windows::audio::AudioPipeline::start(track, audio::BITRATE_KBPS).await {
        Ok(pipeline) => Ok(pipeline),
        Err(error) => {
            tracing::warn!(%error, "Windows audio pipeline unavailable; continuing without audio");
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
    use tokio_tungstenite::WebSocketStream;

    struct FakeServer(TcpListener);

    impl FakeServer {
        async fn start() -> (Self, tokio::task::JoinHandle<Result<()>>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}/agent", listener.local_addr().unwrap());
            let args = Args::parse_from(["agent", "--server-url", &url, "--token", "t"]);
            (Self(listener), tokio::spawn(run_standalone(args)))
        }

        async fn accept(&self) -> TcpStream {
            tokio::time::timeout(Duration::from_secs(10), self.0.accept())
                .await
                .expect("the agent should connect")
                .unwrap()
                .0
        }

        /// Accept a WebSocket and wait for the agent's hello.
        async fn welcome(&self) -> WebSocketStream<TcpStream> {
            let mut ws = tokio_tungstenite::accept_async(self.accept().await)
                .await
                .unwrap();
            let hello = ws.next().await.unwrap().unwrap();
            assert!(hello.to_text().unwrap().contains("hello"));
            ws
        }

        async fn refuse(&self, status: &str) {
            let mut stream = self.accept().await;
            let _ = stream.read(&mut [0; 2048]).await.unwrap();
            let response = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    }

    async fn finished(agent: tokio::task::JoinHandle<Result<()>>) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(5), agent)
            .await
            .expect("the agent should exit")
            .unwrap()
    }

    #[test]
    fn reads_the_token_from_a_file_unless_one_is_given() {
        let path = std::env::temp_dir().join(format!("rkvm-token-{}", std::process::id()));
        let file = path.to_str().unwrap();
        let token = |args: &[&str]| {
            Args::parse_from([&["agent", "--token-file", file], args].concat()).registration_token()
        };
        assert!(token(&[]).is_err());
        std::fs::write(&path, "from-file\n").unwrap();
        assert_eq!(token(&[]).unwrap(), "from-file");
        assert_eq!(token(&["--token", "given"]).unwrap(), "given");
        std::fs::write(&path, "\n").unwrap();
        assert!(token(&[]).is_err());
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn reconnects_after_the_server_goes_away() {
        let (server, agent) = FakeServer::start().await;
        drop(server.welcome().await);
        // Restarting behind a proxy, then refusing tokens without its database.
        server.refuse("502 Bad Gateway").await;
        server.refuse("401 Unauthorized").await;
        let _ws = server.welcome().await;
        assert!(!agent.is_finished());
        agent.abort();
    }

    #[tokio::test]
    async fn exits_when_its_first_attempt_is_refused() {
        let (server, agent) = FakeServer::start().await;
        server.refuse("401 Unauthorized").await;
        let error = finished(agent).await.unwrap_err();
        assert!(error
            .to_string()
            .contains("refused this registration token"));
    }

    #[tokio::test]
    async fn yields_to_the_agent_that_replaced_it() {
        let (server, agent) = FakeServer::start().await;
        let mut ws = server.welcome().await;
        ws.close(Some(CloseFrame {
            code: CloseCode::from(4001),
            reason: "replaced".into(),
        }))
        .await
        .unwrap();
        finished(agent).await.unwrap();
    }

    #[tokio::test]
    async fn notices_a_silent_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/agent", listener.local_addr().unwrap());
        let ping = Duration::from_millis(100);
        let (connected, ws) = tokio::join!(
            server_client::ServerClient::connect(&url, "t", ping),
            async {
                let stream = listener.accept().await.unwrap().0;
                tokio_tungstenite::accept_async(stream).await.unwrap()
            }
        );
        let (_client, mut events) = connected.unwrap();
        let (mut sink, mut stream) = ws.split();

        // Pongs go out while the socket is read, which keeps it open.
        let answering = tokio::time::timeout(ping * 8, async {
            while let Some(Ok(message)) = stream.next().await {
                if message.is_ping() {
                    sink.flush().await.unwrap();
                }
            }
        });
        assert!(answering.await.is_err(), "the agent should stay connected");
        assert!(events.try_recv().is_err() && !events.is_closed());

        // From here on nobody reads the socket, so nobody answers.
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv()).await;
        assert!(event.expect("the agent should give up").is_none());
    }
}
