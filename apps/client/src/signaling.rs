//! Client-side WebRTC session establishment over the server signaling relay.
//!
//! Mirrors the agent's answerer flow: the client is the **offerer**. It opens a
//! `/client` signaling WebSocket, sends a self-contained (non-trickle) offer in
//! a `ConnectRequest`, applies the relayed answer, and waits for the `control`
//! DataChannel to open. The returned [`ClientSession`] is then ready to carry
//! input events to the host.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, Stream, StreamExt};
use remotekvm_protocol::ChannelMessage;
use remotekvm_transport::PeerSession;
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio_tungstenite::{connect_async, tungstenite::protocol::Message};

use crate::media::{DecodedVideoFrame, FrameWaker, MediaPipeline};

const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(20);

/// A connected client-side WebRTC session plus its signaling WebSocket task.
pub struct ClientSession {
    peer: Arc<PeerSession>,
    media: MediaPipeline,
    shutdown: watch::Sender<bool>,
}

impl ClientSession {
    pub async fn send(&self, msg: &ChannelMessage) -> Result<()> {
        self.peer.send(msg).await
    }

    pub fn is_closed(&self) -> bool {
        self.peer.is_closed()
    }

    pub async fn close(&self) -> Result<()> {
        self.shutdown.send_replace(true);
        tokio::time::timeout(Duration::from_secs(3), self.shutdown.closed())
            .await
            .context("timed out closing the remote session")
    }

    pub fn latest_video_frame(&self) -> Option<DecodedVideoFrame> {
        self.media.latest_video_frame()
    }
}

impl Drop for ClientSession {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
    }
}

/// Establish a connected [`ClientSession`] for `session_id`.
///
/// `ws_base` is the server's WebSocket base (e.g. `ws://localhost:8080`);
/// `jwt` is the session token; `session_id` comes from `POST /machines/:id/connect`.
/// `on_video_frame` runs whenever a new frame is ready to be shown.
pub async fn establish_session(
    ws_base: &str,
    jwt: &str,
    session_id: &str,
    on_video_frame: FrameWaker,
) -> Result<ClientSession> {
    let media = MediaPipeline::new(on_video_frame);
    establish_session_with(ws_base, jwt, session_id, media).await
}

async fn establish_session_with(
    ws_base: &str,
    jwt: &str,
    session_id: &str,
    media: MediaPipeline,
) -> Result<ClientSession> {
    let token = url::form_urlencoded::byte_serialize(jwt.as_bytes()).collect::<String>();
    let url = format!("{}/client?token={}", ws_base.trim_end_matches('/'), token);
    let (ws, _) = connect_async(&url)
        .await
        .context("failed to open client signaling websocket")?;

    let session = Arc::new(PeerSession::offerer().await?);
    media.attach_to_session(&session);

    let (mut write, mut read) = ws.split();

    let hello = json!({
        "type": "hello",
        "version": env!("CARGO_PKG_VERSION"),
    });
    write
        .send(Message::Text(hello.to_string()))
        .await
        .context("failed to send client signaling hello")?;

    session.create_offer().await?;
    let offer = session.wait_ice_gathering().await?;

    let req = json!({
        "type": "connect_request",
        "session_id": session_id,
        "client_id": "",
        "offer": offer,
    });
    write
        .send(Message::Text(req.to_string()))
        .await
        .context("failed to send connect_request")?;

    // Wait for the relayed answer (ConnectResponse).
    let answer = tokio::time::timeout(ANSWER_TIMEOUT, wait_for_answer(&mut read, &session))
        .await
        .map_err(|_| anyhow!("timed out waiting for the host's answer"))??;
    session.set_answer(&answer).await?;

    let signaling_session = session.clone();
    let signaling_session_id = session_id.to_string();
    let (shutdown, mut stop) = watch::channel(false);
    tokio::spawn(async move {
        let mut local_ice_done = false;
        loop {
            tokio::select! {
                _ = stop.changed() => {
                    let _ = write.close().await;
                    break;
                }
                msg = read.next() => {
                    let Some(msg) = msg else { break };
                    match msg {
                        Ok(Message::Text(text)) => {
                            if let Err(e) = handle_signal(&text, &signaling_session).await {
                                tracing::warn!(error = %e, "failed to handle signaling message");
                            }
                        }
                        Ok(Message::Close(_)) => break,
                        Ok(_) => {}
                        Err(e) => {
                            tracing::warn!(error = %e, "client signaling websocket read failed");
                            break;
                        }
                    }
                }
                candidate = signaling_session.next_local_ice(), if !local_ice_done => {
                    let Some(candidate) = candidate else {
                        local_ice_done = true;
                        continue;
                    };
                    let msg = json!({
                        "type": "ice_candidate",
                        "session_id": signaling_session_id,
                        "candidate": candidate,
                    });
                    if let Err(e) = write.send(Message::Text(msg.to_string())).await {
                        tracing::warn!(error = %e, "failed to send local ICE candidate");
                        break;
                    }
                }
            }
        }
        // Includes cancellation during connect, when the UI drops the
        // pending result without an explicit ClientSession::close call.
        if let Err(error) = signaling_session.close().await {
            tracing::warn!(%error, "closing WebRTC session failed");
        }
    });

    if let Err(error) = session.wait_channel_open(CHANNEL_OPEN_TIMEOUT).await {
        shutdown.send_replace(true);
        return Err(error);
    }
    Ok(ClientSession {
        peer: session,
        media,
        shutdown,
    })
}

async fn wait_for_answer<S>(read: &mut S, session: &PeerSession) -> Result<String>
where
    S: Stream<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    while let Some(msg) = read.next().await {
        if let Message::Text(text) = msg.context("signaling websocket error")? {
            let v = handle_signal(&text, session).await?;
            if v["type"] == "connect_response" {
                match v["status"].as_str() {
                    Some("accepted") | None => {}
                    Some(status) => return Err(anyhow!("host rejected session: {status}")),
                }
                return v["answer"]
                    .as_str()
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| anyhow!("connect_response missing answer"));
            }
        }
    }
    Err(anyhow!(
        "signaling websocket closed before an answer arrived"
    ))
}

async fn handle_signal(text: &str, session: &PeerSession) -> Result<Value> {
    let v: Value = serde_json::from_str(text).context("invalid signaling JSON")?;
    if v["type"] == "ice_candidate" {
        if let Some(candidate) = v["candidate"].as_str() {
            session
                .add_remote_ice(candidate.to_string())
                .await
                .context("failed to apply remote ICE candidate")?;
        }
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{AuthFlow, LoopbackReceiver};
    use crate::media::{BufferedAudioSink, DecodedAudioFrame};
    use crate::server_client::ApiClient;
    use remotekvm_protocol::{ControlMessage, PROTOCOL_VERSION};

    /// The tone scripts/smoke.py plays, and one it does not.
    const TONE_HZ: f32 = 1_000.0;
    const OTHER_HZ: f32 = 1_370.0;

    /// Strength of `hz` in the left channel (Goertzel), relative to full scale.
    fn strength(frames: &[DecodedAudioFrame], hz: f32) -> f32 {
        let left: Vec<f32> = frames
            .iter()
            .flat_map(|frame| frame.data.chunks_exact(8))
            .map(|pair| f32::from_le_bytes(pair[..4].try_into().unwrap()))
            .collect();
        let coefficient = 2.0 * (std::f32::consts::TAU * hz / 48_000.0).cos();
        let (mut last, mut before) = (0.0, 0.0);
        for sample in &left {
            (last, before) = (sample + coefficient * last - before, last);
        }
        let power = last * last + before * before - coefficient * last * before;
        2.0 * power.max(0.0).sqrt() / left.len().max(1) as f32
    }

    // scripts/smoke.py runs an isolated server, mock identity provider and agent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires a live agent and isolated test server"]
    async fn live_desktop_round_trip() -> Result<()> {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("remotekvm_client=info")
            .with_test_writer()
            .try_init();
        let base = std::env::var("RKVM_SMOKE_SERVER")?;
        let machine_id = std::env::var("RKVM_SMOKE_MACHINE")?;
        let receiver = LoopbackReceiver::bind()?;
        let url = AuthFlow::new(&base).login_url(&receiver.redirect_uri());
        // Emulate the browser without forwarding the callback cookie to the issuer.
        let browser = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let init = browser.get(url).send().await?.error_for_status()?;
        let cookie = init.headers()["set-cookie"]
            .to_str()?
            .split(';')
            .next()
            .unwrap();
        let auth = browser
            .get(init.headers()["location"].to_str()?)
            .header("X-Smoke-Auth", std::env::var("RKVM_SMOKE_AUTH")?)
            .send()
            .await?
            .error_for_status()?;
        let callback = browser
            .get(auth.headers()["location"].to_str()?)
            .header("cookie", cookie)
            .send()
            .await?
            .error_for_status()?;
        let (response, token) = tokio::join!(
            browser.get(callback.headers()["location"].to_str()?).send(),
            receiver.wait_for_token(Duration::from_secs(10))
        );
        response?.error_for_status()?;
        let token = token?;
        let mut api = ApiClient::new(&format!("{base}/api"));
        api.set_token(&token);
        api.get_me().await?;
        assert!(api
            .get_machines()
            .await?
            .iter()
            .any(|m| m.id == machine_id && m.online));
        let (device, queue) = crate::render::headless_device().await.context("no GPU")?;
        let mut renderer =
            egui_wgpu::Renderer::new(&device, wgpu::TextureFormat::Rgba8Unorm, None, 1);
        let ctx = egui::Context::default();
        for pass in 1..=2 {
            let start = std::time::Instant::now();
            let id = api.connect_machine(&machine_id).await?.session_id;
            let sound = Arc::new(BufferedAudioSink::default());
            let session = establish_session_with(
                &base.replace("http://", "ws://"),
                &token,
                &id,
                MediaPipeline::with_audio_sink(sound.clone()),
            )
            .await?;
            session
                .send(&ChannelMessage::Control(ControlMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    client_name: "RemoteKVM smoke test".into(),
                }))
                .await?;
            let reply = tokio::time::timeout(Duration::from_secs(10), session.peer.recv()).await?;
            assert!(matches!(
                reply,
                Some(ChannelMessage::Control(ControlMessage::HostInfo { .. }))
            ));
            let frame = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(frame) = session.latest_video_frame() {
                        break frame;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .context("no decoded video from the agent")?;
            let mut video = crate::render::VideoTexture::default();
            let pixels = crate::render::render_to_rgba(
                &device,
                &queue,
                &mut renderer,
                &ctx,
                640,
                360,
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        video.show_frame(ui, &frame).unwrap();
                    });
                },
            );
            assert!(
                pixels.chunks_exact(4).any(|p| p != &pixels[0..4]),
                "blank render"
            );
            eprintln!(
                "Session {pass} received {}x{} video and a control reply in {:?}",
                frame.width,
                frame.height,
                start.elapsed()
            );
            let (tone, other) = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let frames = sound.drain();
                    let heard = (strength(&frames, TONE_HZ), strength(&frames, OTHER_HZ));
                    if heard.0 > 0.001 && heard.0 > heard.1 * 10.0 {
                        break heard;
                    }
                }
            })
            .await
            .context("the tone playing on the host did not arrive")?;
            eprintln!(
                "Session {pass} received the host's sound: tone {tone:.4}, beside it {other:.5}"
            );
            session.close().await?;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Ok(())
    }
}
