use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use std::time::Duration;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{self, protocol::Message},
};

use crate::signaling::ConnectionRequest;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const PING_INTERVAL: Duration = Duration::from_secs(20);
/// Pings that may go unanswered before the connection counts as lost.
const MISSED_PINGS: u32 = 3;
/// Close code the server sends when it drops this connection for a newer one.
const CLOSE_REPLACED: u16 = 4001;
/// Close code the server sends when the machine token was rotated or deleted.
const CLOSE_REVOKED: u16 = 4002;

/// What the server wants from this agent.
#[derive(Debug)]
pub enum ServerEvent {
    Connect(ConnectionRequest),
    /// Another connection took over this machine. Reconnecting would only take
    /// it back, and the two agents would keep displacing each other.
    Replaced,
    /// The registration token was rotated or the machine deleted; terminate
    /// all active WebRTC sessions immediately.
    Revoked,
}

/// Whether a connection attempt failed because the server refused the token.
pub fn is_refused(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<tungstenite::Error>(),
        Some(tungstenite::Error::Http(response)) if matches!(response.status().as_u16(), 401 | 403)
    )
}

/// WebSocket client for the SaaS coordination server.
///
/// Holds a **single persistent** connection: a reader task surfaces inbound
/// `ConnectRequest`s and answers heartbeats, while outbound signaling
/// (answers, ICE candidates) is sent over the same socket via an mpsc queue.
///
/// (A previous version opened a fresh WebSocket per message, which — with the
/// relay's per-connection registration — would repeatedly flap the machine
/// offline and evict the persistent registration.)
pub struct ServerClient {
    outbound: UnboundedSender<Message>,
    /// Reader + writer tasks, aborted when the client is dropped so a discarded
    /// connection (e.g. during a reconnect) doesn't leak tasks or the socket.
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for ServerClient {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl ServerClient {
    /// Connect, send `hello`, and start the reader/writer tasks. Returns the
    /// client plus a receiver of server events, which ends with the connection.
    ///
    /// The server is pinged every `ping_interval`. A connection that is lost
    /// without closing, for example while this machine sleeps, is otherwise
    /// silent forever.
    pub async fn connect(
        url: &str,
        token: &str,
        ping_interval: Duration,
    ) -> Result<(Self, UnboundedReceiver<ServerEvent>)> {
        let url_with_token = format!("{}?token={}", url, urlencoding::encode(token));
        let (ws_stream, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(&url_with_token))
            .await
            .context("Timed out connecting to SaaS server WebSocket")?
            .context("Failed to connect to SaaS server WebSocket")?;

        let (mut write, mut read) = ws_stream.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
        let (req_tx, req_rx) = mpsc::unbounded_channel::<ServerEvent>();

        // Announce ourselves.
        let hello = serde_json::json!({ "type": "hello", "version": env!("CARGO_PKG_VERSION") });
        out_tx
            .send(Message::Text(hello.to_string()))
            .ok()
            .context("failed to enqueue hello")?;

        // Writer task: drain the outbound queue onto the socket.
        let writer = tokio::spawn(async move {
            let first_ping = tokio::time::Instant::now() + ping_interval;
            let mut pings = tokio::time::interval_at(first_ping, ping_interval);
            pings.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                let msg = tokio::select! {
                    msg = out_rx.recv() => msg,
                    _ = pings.tick() => Some(Message::Ping(Vec::new())),
                };
                let Some(msg) = msg else { break };
                if matches!(msg, Message::Close(_)) {
                    let _ = write.close().await;
                    break;
                }
                if let Err(e) = write.send(msg).await {
                    tracing::warn!(error = %e, "failed to send on agent websocket");
                    break;
                }
            }
        });

        // Reader task: dispatch inbound messages.
        let reader_out = out_tx.clone();
        let reader = tokio::spawn(async move {
            loop {
                let msg =
                    match tokio::time::timeout(ping_interval * MISSED_PINGS, read.next()).await {
                        Ok(Some(msg)) => msg,
                        Ok(None) => break,
                        Err(_) => {
                            tracing::warn!("server stopped answering pings");
                            break;
                        }
                    };
                match msg {
                    Ok(Message::Text(text)) => {
                        if let Ok(signal) = serde_json::from_str::<ServerSignal>(&text) {
                            match signal {
                                ServerSignal::ConnectRequest { session_id, offer }
                                | ServerSignal::SignalingOffer { session_id, offer } => {
                                    let request = ConnectionRequest { session_id, offer };
                                    let _ = req_tx.send(ServerEvent::Connect(request));
                                }
                                ServerSignal::Heartbeat => {
                                    let hb = serde_json::json!({ "type": "heartbeat" });
                                    let _ = reader_out.send(Message::Text(hb.to_string()));
                                }
                                _ => tracing::debug!("received signal: {:?}", signal),
                            }
                        }
                    }
                    Ok(Message::Close(Some(frame))) if u16::from(frame.code) == CLOSE_REPLACED => {
                        let _ = req_tx.send(ServerEvent::Replaced);
                        break;
                    }
                    Ok(Message::Close(Some(frame))) if u16::from(frame.code) == CLOSE_REVOKED => {
                        let _ = req_tx.send(ServerEvent::Revoked);
                        break;
                    }
                    Ok(Message::Close(_)) | Err(_) => {
                        tracing::warn!("server closed agent websocket connection");
                        break;
                    }
                    _ => {}
                }
            }
        });

        Ok((
            Self {
                outbound: out_tx,
                tasks: vec![writer, reader],
            },
            req_rx,
        ))
    }

    /// Give the writer a chance to send the close frame before task teardown.
    pub async fn close(&self) {
        if self.outbound.send(Message::Close(None)).is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(2), self.outbound.closed()).await;
        }
    }

    /// Send an SDP answer back to the client via the server.
    pub fn send_answer(&self, session_id: &str, answer: &str) -> Result<()> {
        let msg = serde_json::json!({
            "type": "signaling_answer",
            "session_id": session_id,
            "answer": answer,
        });
        self.outbound
            .send(Message::Text(msg.to_string()))
            .context("agent websocket closed")
    }

    /// Send an ICE candidate to the client via the server.
    ///
    /// Reserved for trickle ICE; the current flow uses non-trickle (candidates
    /// embedded in the answer SDP), so this is not yet called.
    #[allow(dead_code)]
    pub fn send_ice_candidate(&self, session_id: &str, candidate: &str) -> Result<()> {
        let msg = serde_json::json!({
            "type": "ice_candidate",
            "session_id": session_id,
            "candidate": candidate,
        });
        self.outbound
            .send(Message::Text(msg.to_string()))
            .context("agent websocket closed")
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum ServerSignal {
    #[serde(rename = "connect_request")]
    ConnectRequest { session_id: String, offer: String },
    #[serde(rename = "signaling_offer")]
    SignalingOffer { session_id: String, offer: String },
    #[serde(rename = "ice_candidate")]
    IceCandidate {
        #[allow(dead_code)]
        session_id: String,
        #[allow(dead_code)]
        candidate: String,
    },
    #[serde(rename = "heartbeat")]
    Heartbeat,
    #[serde(rename = "machine_status")]
    MachineStatus,
}
