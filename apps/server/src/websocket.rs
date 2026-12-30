use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket},
        Query, State, WebSocketUpgrade,
    },
    response::Response,
};
use redis::{aio::ConnectionManager, AsyncCommands};
use serde::{Deserialize, Serialize};
use serde_json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;
use tracing::{error, info, warn};

use crate::auth::validate_token;
use crate::config::Config;
use crate::db::Database;
use crate::error::ApiError;
use crate::state::AppState;

const WS_CHANNEL_SIZE: usize = 64;
/// Maximum WebSocket text frame/message size accepted on signaling sockets (256 KiB).
const MAX_WS_MESSAGE_BYTES: usize = 256 * 1024;
/// How long a relayed message may wait for room in the peer's queue.
const RELAY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one WebSocket write may take before the connection is given up.
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_KEEPALIVE: Duration = Duration::from_secs(30);
/// Pings that may go unanswered before a connection counts as lost.
const MISSED_PINGS: u32 = 3;
/// Tells an agent that a newer connection took its place, so that it does not
/// reconnect and take the place back.
const CLOSE_REPLACED: u16 = 4001;
/// Tells an agent that its registration token was rotated or its machine deleted,
/// so it immediately terminates active WebRTC sessions and does not keep them alive.
const CLOSE_REVOKED: u16 = 4002;
const REDIS_KEY_PREFIX: &str = "remotekvm:signaling";

/// A registered agent socket: its forward channel plus a unique connection id
/// so a reconnecting agent doesn't get torn down by the old socket's cleanup.
type AgentEntry = (u64, tokio::sync::mpsc::Sender<SignalingMessage>);

/// An agent socket that is still open, whether or not messages go to it.
#[derive(Clone)]
struct AgentSocket {
    machine_id: uuid::Uuid,
    /// Hash of the token the agent connected with.
    token_hash: String,
    /// Tells the socket loop to stop at once, queued messages included.
    stop: Arc<tokio::sync::Notify>,
    /// Closes along with the socket.
    open: tokio::sync::watch::Receiver<()>,
}

type AgentSockets = Arc<std::sync::Mutex<HashMap<u64, AgentSocket>>>;

/// Keeps a socket listed in [`SignalingState::agent_sockets`] until dropped.
struct ListedSocket {
    sockets: AgentSockets,
    conn_id: u64,
    stop: Arc<tokio::sync::Notify>,
    _open: tokio::sync::watch::Sender<()>,
}

impl Drop for ListedSocket {
    fn drop(&mut self) {
        self.sockets.lock().unwrap().remove(&self.conn_id);
    }
}

/// Shared state for WebSocket connections.
#[derive(Clone)]
pub struct SignalingState {
    /// Map of machine_id -> (connection id, agent WebSocket sender)
    agents: Arc<RwLock<HashMap<String, AgentEntry>>>,
    /// Map of connection id -> open agent socket. Unlike `agents`, it includes
    /// sockets that a newer connection has replaced but that are not closed yet.
    agent_sockets: AgentSockets,
    /// Map of session_id -> client WebSocket sender
    clients: Arc<RwLock<HashMap<String, tokio::sync::mpsc::Sender<SignalingMessage>>>>,
    /// Monotonic source of per-connection ids.
    next_conn_id: Arc<std::sync::atomic::AtomicU64>,
    instance_id: String,
    /// How often each socket is pinged and agent presence is refreshed.
    keepalive: Duration,
    /// Held while an agent connects or is torn down, database writes included,
    /// so that an old socket's cleanup cannot overwrite a reconnect. Relaying
    /// never takes it.
    agent_lifecycle: Arc<tokio::sync::Mutex<()>>,
    redis: Option<RedisSignalingStore>,
}

#[derive(Clone)]
struct RedisSignalingStore {
    connection: ConnectionManager,
    instance_id: String,
    ttl_seconds: u64,
}

#[derive(Debug, Clone)]
struct AgentPresence {
    instance_id: String,
    conn_id: u64,
}

impl Default for SignalingState {
    fn default() -> Self {
        Self::new()
    }
}

impl SignalingState {
    pub fn new() -> Self {
        Self {
            agents: Arc::new(RwLock::new(HashMap::new())),
            agent_sockets: Arc::default(),
            clients: Arc::new(RwLock::new(HashMap::new())),
            next_conn_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            instance_id: format!("local-{}", uuid::Uuid::new_v4()),
            keepalive: DEFAULT_KEEPALIVE,
            agent_lifecycle: Arc::new(tokio::sync::Mutex::new(())),
            redis: None,
        }
    }

    pub fn with_keepalive(mut self, period: Duration) -> Self {
        self.keepalive = period;
        self
    }

    pub async fn from_config(config: &Config) -> anyhow::Result<Self> {
        let mut state = Self {
            instance_id: config.signaling_instance_id.clone(),
            keepalive: Duration::from_secs((config.signaling_ttl_seconds / 3).max(10)),
            ..Self::new()
        };

        if let Some(redis_url) = &config.redis_url {
            state.redis = Some(
                RedisSignalingStore::connect(
                    redis_url,
                    config.signaling_instance_id.clone(),
                    config.signaling_ttl_seconds,
                )
                .await?,
            );
            info!(
                instance_id = %config.signaling_instance_id,
                ttl_seconds = config.signaling_ttl_seconds,
                "redis signaling metadata enabled"
            );
        } else {
            info!(
                instance_id = %config.signaling_instance_id,
                "redis signaling metadata disabled; using process-local signaling state"
            );
        }

        Ok(state)
    }

    /// Close out connections recorded by a previous run of this server.
    ///
    /// Sockets do not survive a restart, but their rows do. Without this, a
    /// machine stays listed as online and its open sessions keep accruing usage.
    /// With Redis other instances may own live connections, so leave them be.
    pub async fn clear_stale_connections(&self, db: &Database) -> anyhow::Result<()> {
        if self.redis.is_some() {
            return Ok(());
        }
        let machines = sqlx::query("UPDATE machines SET online = false WHERE online")
            .execute(db.pool())
            .await?
            .rows_affected();
        let sessions = sqlx::query(
            r#"
            UPDATE sessions
            SET status = 'ended',
                ended_at = COALESCE(
                    ended_at,
                    CASE WHEN status = 'pending' THEN started_at ELSE NOW() END
                )
            WHERE status <> 'ended'
            "#,
        )
        .execute(db.pool())
        .await?
        .rows_affected();
        if machines + sessions > 0 {
            info!(
                machines,
                sessions, "cleared connections left by a previous run"
            );
        }
        Ok(())
    }

    fn next_conn_id(&self) -> u64 {
        self.next_conn_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether an agent for `machine_id` currently holds a live socket in this
    /// process.
    ///
    /// Redis, when configured, stores cross-instance presence/routing metadata,
    /// but the actual WebSocket sender channel is still process-local. Until the
    /// relay has Redis/NATS pub-sub forwarding or strict load-balancer affinity,
    /// this local check remains the safe source of truth for "can this process
    /// signal this machine right now".
    pub async fn is_agent_online(&self, machine_id: &str) -> bool {
        if self.agents.read().await.contains_key(machine_id) {
            return true;
        }

        if let Some(presence) = self.redis_agent_presence(machine_id).await {
            warn!(
                machine_id,
                agent_instance_id = %presence.instance_id,
                agent_conn_id = presence.conn_id,
                local_instance_id = %self.instance_id,
                "agent is present in redis on another instance, but websocket relay is process-local"
            );
        }

        false
    }

    /// Push a message to a connected agent.
    ///
    /// Returns `false` if no agent is connected for `machine_id` or its forward
    /// channel is closed or stays full.
    pub async fn notify_agent(&self, machine_id: &str, msg: SignalingMessage) -> bool {
        let tx = {
            let agents = self.agents.read().await;
            agents.get(machine_id).map(|(_, tx)| tx.clone())
        };
        relay(tx, msg).await
    }

    async fn register_agent(
        &self,
        machine_id: &str,
        conn_id: u64,
        tx: tokio::sync::mpsc::Sender<SignalingMessage>,
    ) {
        {
            let mut agents = self.agents.write().await;
            agents.insert(machine_id.to_string(), (conn_id, tx));
        }

        if let Some(redis) = &self.redis {
            if let Err(e) = redis.set_agent_online(machine_id, conn_id).await {
                warn!(error = %e, machine_id, "failed to persist agent presence in redis");
            }
        }
    }

    async fn refresh_agent(&self, machine_id: &str, conn_id: u64) {
        if let Some(redis) = &self.redis {
            if let Err(e) = redis.refresh_agent(machine_id, conn_id).await {
                warn!(error = %e, machine_id, "failed to refresh agent presence in redis");
            }
        }
    }

    async fn unregister_agent_if_current(&self, machine_id: &str, conn_id: u64) -> bool {
        let was_current = {
            let mut agents = self.agents.write().await;
            match agents.get(machine_id) {
                Some((id, _)) if *id == conn_id => {
                    agents.remove(machine_id);
                    true
                }
                _ => false,
            }
        };

        if was_current {
            if let Some(redis) = &self.redis {
                if let Err(e) = redis.clear_agent(machine_id, conn_id).await {
                    warn!(error = %e, machine_id, "failed to clear agent presence from redis");
                }
            }
        }

        was_current
    }

    fn list_socket(
        &self,
        conn_id: u64,
        machine_id: uuid::Uuid,
        token_hash: String,
    ) -> ListedSocket {
        let stop = Arc::new(tokio::sync::Notify::new());
        let (open_tx, open) = tokio::sync::watch::channel(());
        let socket = AgentSocket {
            machine_id,
            token_hash,
            stop: Arc::clone(&stop),
            open,
        };
        self.agent_sockets.lock().unwrap().insert(conn_id, socket);
        ListedSocket {
            sockets: Arc::clone(&self.agent_sockets),
            conn_id,
            stop,
            _open: open_tx,
        }
    }

    /// The open agent sockets of a machine that connected with this token.
    fn sockets_using(&self, machine_id: uuid::Uuid, token_hash: &str) -> Vec<(u64, AgentSocket)> {
        let sockets = self.agent_sockets.lock().unwrap();
        sockets
            .iter()
            .filter(|(_, socket)| {
                socket.machine_id == machine_id && socket.token_hash == token_hash
            })
            .map(|(conn_id, socket)| (*conn_id, socket.clone()))
            .collect()
    }

    pub async fn record_session_route(&self, session_id: &str, machine_id: &str, user_id: &str) {
        if let Some(redis) = &self.redis {
            let agent_instance_id = self
                .redis_agent_presence(machine_id)
                .await
                .map(|presence| presence.instance_id)
                .unwrap_or_else(|| self.instance_id.clone());
            if let Err(e) = redis
                .set_session_route(session_id, machine_id, user_id, &agent_instance_id)
                .await
            {
                warn!(error = %e, session_id, "failed to persist session route in redis");
            }
        }
    }

    async fn register_client_session(
        &self,
        session_id: &str,
        machine_id: &str,
        user_id: &str,
        tx: tokio::sync::mpsc::Sender<SignalingMessage>,
    ) {
        {
            let mut clients = self.clients.write().await;
            clients.insert(session_id.to_string(), tx);
        }

        if let Some(redis) = &self.redis {
            let agent_instance_id = self
                .redis_agent_presence(machine_id)
                .await
                .map(|presence| presence.instance_id)
                .unwrap_or_else(|| self.instance_id.clone());
            if let Err(e) = redis
                .set_session_route(session_id, machine_id, user_id, &agent_instance_id)
                .await
            {
                warn!(error = %e, session_id, "failed to refresh session route in redis");
            }
        }
    }

    async fn unregister_client_sessions(&self, session_ids: &[String]) {
        {
            let mut clients = self.clients.write().await;
            for session_id in session_ids {
                clients.remove(session_id);
            }
        }

        if let Some(redis) = &self.redis {
            for session_id in session_ids {
                if let Err(e) = redis.clear_session_route(session_id).await {
                    warn!(error = %e, session_id, "failed to clear session route from redis");
                }
            }
        }
    }

    async fn send_to_client(&self, session_id: &str, msg: SignalingMessage) -> bool {
        let tx = self.clients.read().await.get(session_id).cloned();
        relay(tx, msg).await
    }

    async fn redis_agent_presence(&self, machine_id: &str) -> Option<AgentPresence> {
        let redis = self.redis.as_ref()?;
        match redis.agent_presence(machine_id).await {
            Ok(presence) => presence,
            Err(e) => {
                warn!(error = %e, machine_id, "failed to read agent presence from redis");
                None
            }
        }
    }
}

/// Queue `msg` for a peer. Takes an owned sender so callers release the routing
/// table before waiting for room in one peer's queue.
async fn relay(
    tx: Option<tokio::sync::mpsc::Sender<SignalingMessage>>,
    msg: SignalingMessage,
) -> bool {
    match tx {
        Some(tx) => tx.send_timeout(msg, RELAY_TIMEOUT).await.is_ok(),
        None => false,
    }
}

/// Pings a socket and notices when the peer stops answering. A connection that
/// drops without a close frame (sleep, network change) otherwise looks alive.
struct Keepalive {
    ticks: tokio::time::Interval,
    last_seen: tokio::time::Instant,
}

impl Keepalive {
    fn new(period: Duration) -> Self {
        let now = tokio::time::Instant::now();
        let mut ticks = tokio::time::interval_at(now + period, period);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            ticks,
            last_seen: now,
        }
    }

    /// Any inbound frame, including the pong to our ping, proves the peer lives.
    fn seen(&mut self) {
        self.last_seen = tokio::time::Instant::now();
    }

    /// Wait for the next ping. Returns `false` once the peer has been silent
    /// for [`MISSED_PINGS`] periods.
    async fn tick(&mut self) -> bool {
        self.ticks.tick().await;
        self.last_seen.elapsed() <= self.ticks.period() * MISSED_PINGS
    }
}

async fn send_frame(socket: &mut WebSocket, frame: Message) -> anyhow::Result<()> {
    tokio::time::timeout(WS_SEND_TIMEOUT, socket.send(frame)).await??;
    Ok(())
}

impl RedisSignalingStore {
    async fn connect(url: &str, instance_id: String, ttl_seconds: u64) -> anyhow::Result<Self> {
        let client = redis::Client::open(url)?;
        let connection = ConnectionManager::new(client).await?;
        Ok(Self {
            connection,
            instance_id,
            ttl_seconds,
        })
    }

    async fn set_agent_online(&self, machine_id: &str, conn_id: u64) -> redis::RedisResult<()> {
        let key = agent_key(machine_id);
        let now = now_millis();
        let mut conn = self.connection.clone();
        redis::pipe()
            .atomic()
            .cmd("HSET")
            .arg(&key)
            .arg("machine_id")
            .arg(machine_id)
            .arg("instance_id")
            .arg(&self.instance_id)
            .arg("conn_id")
            .arg(conn_id)
            .arg("connected_at_ms")
            .arg(now)
            .arg("last_seen_ms")
            .arg(now)
            .cmd("EXPIRE")
            .arg(&key)
            .arg(self.ttl_seconds)
            .query_async::<_, ()>(&mut conn)
            .await
    }

    async fn refresh_agent(&self, machine_id: &str, conn_id: u64) -> redis::RedisResult<()> {
        let key = agent_key(machine_id);
        let mut conn = self.connection.clone();
        let _: i32 = redis::Script::new(
            r#"
            if redis.call("HGET", KEYS[1], "instance_id") == ARGV[1]
              and redis.call("HGET", KEYS[1], "conn_id") == ARGV[2] then
              redis.call("HSET", KEYS[1], "last_seen_ms", ARGV[3])
              redis.call("EXPIRE", KEYS[1], ARGV[4])
              return 1
            end
            return 0
            "#,
        )
        .key(key)
        .arg(&self.instance_id)
        .arg(conn_id.to_string())
        .arg(now_millis().to_string())
        .arg(self.ttl_seconds.to_string())
        .invoke_async(&mut conn)
        .await?;
        Ok(())
    }

    async fn clear_agent(&self, machine_id: &str, conn_id: u64) -> redis::RedisResult<()> {
        let key = agent_key(machine_id);
        let mut conn = self.connection.clone();
        let _: i32 = redis::Script::new(
            r#"
            if redis.call("HGET", KEYS[1], "instance_id") == ARGV[1]
              and redis.call("HGET", KEYS[1], "conn_id") == ARGV[2] then
              return redis.call("DEL", KEYS[1])
            end
            return 0
            "#,
        )
        .key(key)
        .arg(&self.instance_id)
        .arg(conn_id.to_string())
        .invoke_async(&mut conn)
        .await?;
        Ok(())
    }

    async fn agent_presence(&self, machine_id: &str) -> redis::RedisResult<Option<AgentPresence>> {
        let key = agent_key(machine_id);
        let mut conn = self.connection.clone();
        let fields: HashMap<String, String> = conn.hgetall(key).await?;
        if fields.is_empty() {
            return Ok(None);
        }

        let Some(instance_id) = fields.get("instance_id").cloned() else {
            return Ok(None);
        };
        let conn_id = fields
            .get("conn_id")
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_default();

        Ok(Some(AgentPresence {
            instance_id,
            conn_id,
        }))
    }

    async fn set_session_route(
        &self,
        session_id: &str,
        machine_id: &str,
        user_id: &str,
        agent_instance_id: &str,
    ) -> redis::RedisResult<()> {
        let key = session_key(session_id);
        let mut conn = self.connection.clone();
        redis::pipe()
            .atomic()
            .cmd("HSET")
            .arg(&key)
            .arg("session_id")
            .arg(session_id)
            .arg("machine_id")
            .arg(machine_id)
            .arg("user_id")
            .arg(user_id)
            .arg("agent_instance_id")
            .arg(agent_instance_id)
            .arg("client_instance_id")
            .arg(&self.instance_id)
            .arg("updated_at_ms")
            .arg(now_millis())
            .cmd("EXPIRE")
            .arg(&key)
            .arg(self.ttl_seconds)
            .query_async::<_, ()>(&mut conn)
            .await
    }

    async fn clear_session_route(&self, session_id: &str) -> redis::RedisResult<()> {
        let mut conn = self.connection.clone();
        conn.del(session_key(session_id)).await
    }
}

fn agent_key(machine_id: &str) -> String {
    format!("{REDIS_KEY_PREFIX}:agent:{machine_id}")
}

fn session_key(session_id: &str) -> String {
    format!("{REDIS_KEY_PREFIX}:session:{session_id}")
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
pub enum SignalingMessage {
    #[serde(rename = "connect_request")]
    ConnectRequest {
        session_id: String,
        client_id: String,
        offer: String,
    },
    #[serde(rename = "connect_response")]
    ConnectResponse {
        session_id: String,
        status: String,
        answer: Option<String>,
    },
    #[serde(rename = "signaling_offer")]
    SignalingOffer { session_id: String, offer: String },
    #[serde(rename = "signaling_answer")]
    SignalingAnswer { session_id: String, answer: String },
    #[serde(rename = "ice_candidate")]
    IceCandidate {
        session_id: String,
        candidate: String,
    },
    #[serde(rename = "heartbeat")]
    Heartbeat,
    #[serde(rename = "hello")]
    Hello {
        machine_id: Option<String>,
        version: Option<String>,
    },
    #[serde(rename = "machine_status")]
    MachineStatus {
        online: bool,
        tailscale_ip: Option<String>,
    },
}

// --- Agent WebSocket ---

#[derive(Debug, Deserialize)]
pub struct AgentTokenQuery {
    pub token: String,
}

pub async fn agent_ws_handler(
    ws: WebSocketUpgrade,
    Query(query): Query<AgentTokenQuery>,
    State(state): State<Arc<AppState>>,
) -> Result<Response, ApiError> {
    // Validate registration token *before* upgrading the connection
    let token_hash = crate::util::hash_token(&query.token);
    let machine_id = validate_agent_token(&token_hash, &state)
        .await
        .ok_or(ApiError::Unauthorized)?;

    Ok(ws
        .max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_agent_socket(socket, state, machine_id, token_hash)))
}

async fn handle_agent_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    machine_id: uuid::Uuid,
    token_hash: String,
) {
    info!(machine_id = %machine_id, "agent websocket connected");

    // Create a bounded channel for forwarding messages to this agent. The
    // connection id lets cleanup distinguish "my socket" from a newer one that
    // reconnected for the same machine while this one was tearing down.
    let conn_id = state.signaling.next_conn_id();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<SignalingMessage>(WS_CHANNEL_SIZE);
    let connecting = state.signaling.agent_lifecycle.lock().await;
    // Mark machine as online, unless its token changed since it was validated.
    match sqlx::query(
        r#"
        UPDATE machines SET online = true, last_seen = NOW()
        WHERE id = $1 AND registration_token_hash = $2
        "#,
    )
    .bind(machine_id)
    .bind(&token_hash)
    .execute(state.db.pool())
    .await
    {
        Ok(result) if result.rows_affected() == 0 => {
            info!(machine_id = %machine_id, "agent token is no longer current");
            return;
        }
        Ok(_) => {}
        // Without an answer the token may have been revoked.
        Err(e) => {
            error!(error = %e, "failed to mark machine as online");
            return;
        }
    }
    state
        .signaling
        .register_agent(&machine_id.to_string(), conn_id, tx)
        .await;
    let listed = state
        .signaling
        .list_socket(conn_id, machine_id, token_hash.clone());
    drop(connecting);
    let mut keepalive = Keepalive::new(state.signaling.keepalive);

    // Main loop: read from socket and from the forward channel
    loop {
        tokio::select! {
            // Checked first, so that nothing queued is sent once told to stop.
            biased;
            _ = listed.stop.notified() => {
                info!(machine_id = %machine_id, "agent token is no longer current");
                let _ = send_frame(
                    &mut socket,
                    Message::Close(Some(CloseFrame {
                        code: CLOSE_REVOKED,
                        reason: "token revoked".into(),
                    })),
                )
                .await;
                break;
            }
            alive = keepalive.tick() => {
                if !alive {
                    warn!(machine_id = %machine_id, "agent stopped answering pings");
                    break;
                }
                // Another server instance may have changed the token.
                if !agent_token_is_current(&state, machine_id, &token_hash).await {
                    info!(machine_id = %machine_id, "agent token is no longer current");
                    let _ = send_frame(
                        &mut socket,
                        Message::Close(Some(CloseFrame {
                            code: CLOSE_REVOKED,
                            reason: "token revoked".into(),
                        })),
                    )
                    .await;
                    break;
                }
                state.signaling.refresh_agent(&machine_id.to_string(), conn_id).await;
                if let Err(e) = send_frame(&mut socket, Message::Ping(Vec::new())).await {
                    warn!(error = %e, "failed to ping agent");
                    break;
                }
            }
            msg = socket.recv() => {
                keepalive.seen();
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Err(e) = handle_agent_message(&text, &machine_id.to_string(), conn_id, &state).await {
                            warn!(error = %e, "failed to handle agent message");
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        info!("agent websocket closed");
                        break;
                    }
                    Some(Err(e)) => {
                        error!(error = %e, "agent websocket error");
                        break;
                    }
                    _ => {}
                }
            }
            msg = rx.recv() => {
                match msg {
                    Some(signaling_msg) => {
                        let json = match serde_json::to_string(&signaling_msg) {
                            Ok(j) => j,
                            Err(e) => {
                                error!(error = %e, "failed to serialize signaling message");
                                continue;
                            }
                        };
                        if let Err(e) = send_frame(&mut socket, Message::Text(json)).await {
                            error!(error = %e, "failed to send to agent");
                            break;
                        }
                    }
                    None => {
                        let close = CloseFrame {
                            code: CLOSE_REPLACED,
                            reason: "replaced by another connection".into(),
                        };
                        let _ = send_frame(&mut socket, Message::Close(Some(close))).await;
                        break;
                    }
                }
            }
        }
    }

    // Cleanup: only tear down the relay slot / mark offline if it's still *our*
    // connection. A newer socket may have reconnected for this machine while we
    // were shutting down; in that case leave its registration intact.
    let tearing_down = state.signaling.agent_lifecycle.lock().await;
    let was_current = state
        .signaling
        .unregister_agent_if_current(&machine_id.to_string(), conn_id)
        .await;

    if was_current {
        if let Err(e) = record_agent_gone(&state, machine_id, &token_hash).await {
            error!(error = %e, "failed to mark machine as offline and end its sessions");
        }
    }
    drop(tearing_down);

    info!(machine_id = %machine_id, superseded = !was_current, "agent disconnected");
    // `disconnect_agent` waits until the socket is no longer listed.
    drop(socket);
    drop(listed);
}

/// Close a machine's agent connections that were made with the token that has
/// this hash. Call after committing the change that revoked the token, which
/// also has to record that the machine is offline.
///
/// Returns once the sockets are closed. Runs as its own task so that a caller who
/// hangs up cannot leave it half done.
pub async fn disconnect_agent(
    state: Arc<AppState>,
    machine_id: uuid::Uuid,
    revoked_token_hash: String,
) {
    let task = tokio::spawn(async move {
        // An agent that is registering right now either saw the change or is
        // listed once this lock is free.
        let tearing_down = state.signaling.agent_lifecycle.lock().await;
        let sockets = state
            .signaling
            .sockets_using(machine_id, &revoked_token_hash);
        for (conn_id, socket) in &sockets {
            socket.stop.notify_one();
            state
                .signaling
                .unregister_agent_if_current(&machine_id.to_string(), *conn_id)
                .await;
        }
        // The sockets' own cleanup needs the lock.
        drop(tearing_down);
        for (_, mut socket) in sockets {
            // Nothing is ever sent, so this ends when the socket is closed.
            let _ = socket.open.changed().await;
        }
    });
    if let Err(e) = task.await {
        error!(error = %e, "failed to disconnect agent");
    }
}

/// Record that the agent which used this token is gone. Does nothing once the
/// token has changed: the rotation recorded it, and the machine may already have
/// a new agent on another server instance. Hold `agent_lifecycle` while calling.
async fn record_agent_gone(
    state: &AppState,
    machine_id: uuid::Uuid,
    token_hash: &str,
) -> sqlx::Result<()> {
    // The update locks the machine, so its token cannot change before commit.
    let mut tx = state.db.pool().begin().await?;
    let current = sqlx::query(
        "UPDATE machines SET online = false WHERE id = $1 AND registration_token_hash = $2",
    )
    .bind(machine_id)
    .bind(token_hash)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if current {
        end_machine_sessions(&mut *tx, machine_id).await?;
    }
    tx.commit().await
}

/// Whether the token an agent connected with still belongs to its machine. A
/// database error counts as yes, so an outage does not drop every agent.
async fn agent_token_is_current(
    state: &AppState,
    machine_id: uuid::Uuid,
    token_hash: &str,
) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM machines WHERE id = $1 AND registration_token_hash = $2)",
    )
    .bind(machine_id)
    .bind(token_hash)
    .fetch_one(state.db.pool())
    .await
    .unwrap_or_else(|e| {
        warn!(error = %e, "failed to check agent token");
        true
    })
}

async fn validate_agent_token(token_hash: &str, state: &AppState) -> Option<uuid::Uuid> {
    let result = sqlx::query_as::<_, MachineIdRow>(
        "SELECT id FROM machines WHERE registration_token_hash = $1",
    )
    .bind(token_hash)
    .fetch_optional(state.db.pool())
    .await;

    match result {
        Ok(Some(row)) => Some(row.id),
        _ => None,
    }
}

fn parse_signaling_frame(text: &str) -> anyhow::Result<SignalingMessage> {
    if text.len() > MAX_WS_MESSAGE_BYTES {
        anyhow::bail!(
            "signaling frame exceeds {MAX_WS_MESSAGE_BYTES} byte limit ({} bytes)",
            text.len()
        );
    }
    Ok(serde_json::from_str(text)?)
}

async fn handle_agent_message(
    text: &str,
    machine_id: &str,
    conn_id: u64,
    state: &AppState,
) -> anyhow::Result<()> {
    let msg = parse_signaling_frame(text)?;

    match msg {
        SignalingMessage::SignalingAnswer { session_id, answer } => {
            // A compromised agent must not be able to answer (and thus inject its
            // SDP into) a session that belongs to a different machine, nor inflate
            // another session's usage counters. Bind every relayed message to a
            // session owned by this authenticated machine.
            if !session_belongs_to_machine(state, &session_id, machine_id).await? {
                warn!(
                    machine_id,
                    session_id, "agent sent answer for a session it does not own; dropping"
                );
                return Ok(());
            }
            mark_session_active(state, &session_id).await?;
            record_session_usage(state, &session_id, text.len() as i64, 0).await?;
            // Forward answer to the client
            let _ = state
                .signaling
                .send_to_client(
                    &session_id,
                    SignalingMessage::ConnectResponse {
                        session_id: session_id.clone(),
                        status: "accepted".to_string(),
                        answer: Some(answer),
                    },
                )
                .await;
        }
        SignalingMessage::IceCandidate {
            session_id,
            candidate,
        } => {
            if !session_belongs_to_machine(state, &session_id, machine_id).await? {
                warn!(
                    machine_id,
                    session_id, "agent sent ICE for a session it does not own; dropping"
                );
                return Ok(());
            }
            record_session_usage(state, &session_id, text.len() as i64, 0).await?;
            // Forward ICE candidate to the client
            let _ = state
                .signaling
                .send_to_client(
                    &session_id,
                    SignalingMessage::IceCandidate {
                        session_id: session_id.clone(),
                        candidate,
                    },
                )
                .await;
        }
        SignalingMessage::Heartbeat => {
            // Heartbeat received, agent is alive
            state.signaling.refresh_agent(machine_id, conn_id).await;
            info!("agent heartbeat");
        }
        _ => {
            info!("agent message: {:?}", msg);
        }
    }

    Ok(())
}

// --- Client WebSocket ---

#[derive(Debug, Deserialize)]
pub struct ClientTokenQuery {
    pub token: String,
}

pub async fn client_ws_handler(
    ws: WebSocketUpgrade,
    Query(query): Query<ClientTokenQuery>,
    State(state): State<Arc<AppState>>,
) -> Result<Response, ApiError> {
    // Validate JWT *before* upgrading the connection
    let claims = validate_token(&query.token, &state.config.jwt_secret)
        .map_err(|_| ApiError::Unauthorized)?;

    Ok(ws
        .max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_client_socket(socket, state, claims.sub, claims.exp)))
}

async fn handle_client_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    user_id: String,
    token_exp: usize,
) {
    info!(user_id = %user_id, "client websocket connected");

    // Create a bounded channel for forwarding messages to this client
    let (tx, mut rx) = tokio::sync::mpsc::channel::<SignalingMessage>(WS_CHANNEL_SIZE);

    // Track which sessions this client owns for cleanup
    let mut owned_sessions: Vec<String> = Vec::new();
    let mut keepalive = Keepalive::new(state.signaling.keepalive);

    // Main loop
    loop {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as usize;
        if now_secs >= token_exp {
            info!(user_id = %user_id, "client JWT expired; closing websocket");
            break;
        }
        let until_expiry = Duration::from_secs((token_exp - now_secs) as u64);

        tokio::select! {
            _ = tokio::time::sleep(until_expiry) => {
                info!(user_id = %user_id, "client JWT expired; closing websocket");
                break;
            }
            alive = keepalive.tick() => {
                if !alive {
                    warn!(user_id = %user_id, "client stopped answering pings");
                    break;
                }
                if let Err(e) = send_frame(&mut socket, Message::Ping(Vec::new())).await {
                    warn!(error = %e, "failed to ping client");
                    break;
                }
            }
            msg = socket.recv() => {
                keepalive.seen();
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Err(e) = handle_client_message(
                            &text, &user_id, &state, &tx, &mut owned_sessions
                        ).await {
                            warn!(error = %e, "failed to handle client message");
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        info!("client websocket closed");
                        break;
                    }
                    Some(Err(e)) => {
                        error!(error = %e, "client websocket error");
                        break;
                    }
                    _ => {}
                }
            }
            msg = rx.recv() => {
                match msg {
                    Some(signaling_msg) => {
                        let json = match serde_json::to_string(&signaling_msg) {
                            Ok(j) => j,
                            Err(e) => {
                                error!(error = %e, "failed to serialize signaling message");
                                continue;
                            }
                        };
                        if let Err(e) = send_frame(&mut socket, Message::Text(json)).await {
                            error!(error = %e, "failed to send to client");
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }

    // Cleanup: remove only this client's owned sessions
    state
        .signaling
        .unregister_client_sessions(&owned_sessions)
        .await;
    for session_id in owned_sessions {
        if let Err(e) = mark_session_ended(&state, &session_id).await {
            warn!(error = %e, session_id = %session_id, "failed to end client session");
        }
    }

    info!(user_id = %user_id, "client disconnected");
}

async fn handle_client_message(
    text: &str,
    user_id: &str,
    state: &AppState,
    client_tx: &tokio::sync::mpsc::Sender<SignalingMessage>,
    owned_sessions: &mut Vec<String>,
) -> anyhow::Result<()> {
    let msg = parse_signaling_frame(text)?;

    match msg {
        SignalingMessage::ConnectRequest {
            session_id, offer, ..
        } => {
            // Verify session ownership and reject ended-session replay before relaying.
            // Leave status as 'pending' until the agent sends SignalingAnswer so an
            // unanswered session still records zero duration on disconnect.
            let parsed_id = uuid::Uuid::parse_str(&session_id)?;
            let parsed_user = uuid::Uuid::parse_str(user_id)?;
            let session = sqlx::query_as::<_, SessionOwnerRow>(
                "SELECT user_id, machine_id FROM sessions WHERE id = $1 AND user_id = $2 AND status <> 'ended'",
            )
            .bind(parsed_id)
            .bind(parsed_user)
            .fetch_optional(state.db.pool())
            .await?;

            if let Some(session) = session {
                // Register client for this session
                state
                    .signaling
                    .register_client_session(
                        &session_id,
                        &session.machine_id.to_string(),
                        user_id,
                        client_tx.clone(),
                    )
                    .await;
                if !owned_sessions.contains(&session_id) {
                    owned_sessions.push(session_id.clone());
                }
                record_session_usage(state, &session_id, 0, text.len() as i64).await?;

                // Forward to agent
                let _ = state
                    .signaling
                    .notify_agent(
                        &session.machine_id.to_string(),
                        SignalingMessage::ConnectRequest {
                            session_id: session_id.clone(),
                            client_id: user_id.to_string(),
                            offer,
                        },
                    )
                    .await;
            } else {
                warn!(
                    session_id = %session_id,
                    "rejected ConnectRequest for missing, non-owned, or ended session"
                );
            }
        }
        SignalingMessage::SignalingOffer { session_id, offer } => {
            // Verify session ownership, reject ended-session replay, and track in
            // owned_sessions so client disconnect marks the session ended.
            let parsed_id = uuid::Uuid::parse_str(&session_id)?;
            let parsed_user = uuid::Uuid::parse_str(user_id)?;
            let session = sqlx::query_as::<_, SessionOwnerRow>(
                "SELECT user_id, machine_id FROM sessions WHERE id = $1 AND user_id = $2 AND status <> 'ended'",
            )
            .bind(parsed_id)
            .bind(parsed_user)
            .fetch_optional(state.db.pool())
            .await?;

            if let Some(session) = session {
                state
                    .signaling
                    .register_client_session(
                        &session_id,
                        &session.machine_id.to_string(),
                        user_id,
                        client_tx.clone(),
                    )
                    .await;
                if !owned_sessions.contains(&session_id) {
                    owned_sessions.push(session_id.clone());
                }
                record_session_usage(state, &session_id, 0, text.len() as i64).await?;

                // Forward offer to agent
                let _ = state
                    .signaling
                    .notify_agent(
                        &session.machine_id.to_string(),
                        SignalingMessage::SignalingOffer { session_id, offer },
                    )
                    .await;
            } else {
                warn!(
                    session_id = %session_id,
                    "rejected SignalingOffer for missing, non-owned, or ended session"
                );
            }
        }
        SignalingMessage::IceCandidate {
            session_id,
            candidate,
        } => {
            // Verify session ownership
            let session = sqlx::query_as::<_, SessionOwnerRow>(
                "SELECT user_id, machine_id FROM sessions WHERE id = $1",
            )
            .bind(uuid::Uuid::parse_str(&session_id)?)
            .fetch_optional(state.db.pool())
            .await?;

            if let Some(session) = session {
                if session.user_id.to_string() != user_id {
                    warn!(session_id = %session_id, "session ownership mismatch");
                    return Ok(());
                }

                record_session_usage(state, &session_id, 0, text.len() as i64).await?;

                // Forward ICE candidate to agent
                let _ = state
                    .signaling
                    .notify_agent(
                        &session.machine_id.to_string(),
                        SignalingMessage::IceCandidate {
                            session_id,
                            candidate,
                        },
                    )
                    .await;
            }
        }
        _ => {
            info!("client message: {:?}", msg);
        }
    }

    Ok(())
}

#[derive(sqlx::FromRow)]
struct MachineIdRow {
    id: uuid::Uuid,
}

#[derive(sqlx::FromRow)]
struct SessionOwnerRow {
    user_id: uuid::Uuid,
    machine_id: uuid::Uuid,
}

/// Whether `session_id` exists and is owned by `machine_id`. Used to reject an
/// agent relaying signaling for sessions belonging to other machines/tenants.
async fn session_belongs_to_machine(
    state: &AppState,
    session_id: &str,
    machine_id: &str,
) -> anyhow::Result<bool> {
    let session_uuid = uuid::Uuid::parse_str(session_id)?;
    let machine_uuid = uuid::Uuid::parse_str(machine_id)?;
    let row = sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS(SELECT 1 FROM sessions WHERE id = $1 AND machine_id = $2)"#,
    )
    .bind(session_uuid)
    .bind(machine_uuid)
    .fetch_one(state.db.pool())
    .await?;
    Ok(row)
}

async fn mark_session_active(state: &AppState, session_id: &str) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        UPDATE sessions
        SET status = 'active'
        WHERE id = $1 AND status = 'pending'
        "#,
    )
    .bind(uuid::Uuid::parse_str(session_id)?)
    .execute(state.db.pool())
    .await?;
    Ok(())
}

async fn record_session_usage(
    state: &AppState,
    session_id: &str,
    bytes_sent: i64,
    bytes_received: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        UPDATE sessions
        SET bytes_sent = bytes_sent + $2,
            bytes_received = bytes_received + $3
        WHERE id = $1
        "#,
    )
    .bind(uuid::Uuid::parse_str(session_id)?)
    .bind(bytes_sent)
    .bind(bytes_received)
    .execute(state.db.pool())
    .await?;
    Ok(())
}

/// End a session. One that was never answered did not run, so it gets no length.
async fn mark_session_ended(state: &AppState, session_id: &str) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        UPDATE sessions
        SET status = 'ended',
            ended_at = COALESCE(
                ended_at,
                CASE WHEN status = 'pending' THEN started_at ELSE NOW() END
            )
        WHERE id = $1 AND status <> 'ended'
        "#,
    )
    .bind(uuid::Uuid::parse_str(session_id)?)
    .execute(state.db.pool())
    .await?;
    Ok(())
}

pub(crate) async fn end_machine_sessions(
    db: impl sqlx::PgExecutor<'_>,
    machine_id: uuid::Uuid,
) -> sqlx::Result<()> {
    sqlx::query(
        r#"
        UPDATE sessions
        SET status = 'ended',
            ended_at = COALESCE(
                ended_at,
                CASE WHEN status = 'pending' THEN started_at ELSE NOW() END
            )
        WHERE machine_id = $1 AND status <> 'ended'
        "#,
    )
    .bind(machine_id)
    .execute(db)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_revoked_token_selects_only_the_open_sockets_that_used_it() {
        let signaling = SignalingState::new();
        let (machine, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let replaced = signaling.list_socket(1, machine, "old".into());
        let _current = signaling.list_socket(2, machine, "old".into());
        let _new_token = signaling.list_socket(3, machine, "new".into());
        let _elsewhere = signaling.list_socket(4, other, "old".into());
        let selected = || {
            let sockets = signaling.sockets_using(machine, "old");
            let mut ids: Vec<u64> = sockets.into_iter().map(|(id, _)| id).collect();
            ids.sort_unstable();
            ids
        };

        assert_eq!(selected(), [1, 2]);
        drop(replaced);
        assert_eq!(selected(), [2]);
    }

    #[tokio::test]
    async fn a_full_queue_does_not_hold_up_other_machines() {
        let signaling = SignalingState::new();
        let (tx, _unread) = tokio::sync::mpsc::channel(1);
        signaling.register_agent("busy", 1, tx).await;
        assert!(
            signaling
                .notify_agent("busy", SignalingMessage::Heartbeat)
                .await
        );

        // The queue is full now, so this send waits.
        let waiting = tokio::spawn({
            let signaling = signaling.clone();
            async move {
                signaling
                    .notify_agent("busy", SignalingMessage::Heartbeat)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());

        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        tokio::time::timeout(Duration::from_secs(1), async {
            signaling.register_agent("other", 2, tx).await;
            assert!(signaling.is_agent_online("other").await);
        })
        .await
        .expect("another machine must be able to register meanwhile");
        waiting.abort();
    }

    #[test]
    fn fuzz_websocket_signaling_frame_parser_1500_adversarial_inputs() {
        // Oversized frame must be rejected cleanly before deserializing.
        let huge = format!(
            r#"{{"type":"ice_candidate","session_id":"s","candidate":"{}"}}"#,
            "A".repeat(MAX_WS_MESSAGE_BYTES + 16)
        );
        assert!(parse_signaling_frame(&huge).is_err());

        // Deeply nested JSON must not overflow stack or panic.
        let nested = "[".repeat(2000) + &"]".repeat(2000);
        assert!(parse_signaling_frame(&nested).is_err());

        let valid_seeds = [
            r#"{"type":"heartbeat"}"#,
            r#"{"type":"hello","machine_id":"m1","version":"0.0.1"}"#,
            r#"{"type":"connect_request","session_id":"s1","client_id":"c1","offer":"v=0"}"#,
            r#"{"type":"connect_response","session_id":"s1","status":"accepted","answer":"v=0"}"#,
            r#"{"type":"signaling_offer","session_id":"s1","offer":"v=0"}"#,
            r#"{"type":"signaling_answer","session_id":"s1","answer":"v=0"}"#,
            r#"{"type":"ice_candidate","session_id":"s1","candidate":"cand"}"#,
            r#"{"type":"machine_status","online":true,"tailscale_ip":null}"#,
        ];
        for seed in valid_seeds {
            assert!(
                parse_signaling_frame(seed).is_ok(),
                "valid seed failed: {seed}"
            );
        }

        // Deterministic PRNG mutations across 1,500 frames.
        let mut state: u64 = 0x51a7_9900_beef_f00d;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for i in 0..1500usize {
            let candidate = match i % 4 {
                0 => {
                    // Mutate a valid seed JSON string.
                    let mut b = valid_seeds[i % valid_seeds.len()].as_bytes().to_vec();
                    let flips = 1 + (next() as usize % 6);
                    for _ in 0..flips {
                        let idx = next() as usize % b.len();
                        b[idx] = (next() & 0x7f) as u8;
                    }
                    String::from_utf8_lossy(&b).into_owned()
                }
                1 => {
                    // Truncate a valid seed at a random boundary.
                    let s = valid_seeds[i % valid_seeds.len()];
                    let cut = next() as usize % (s.len() + 1);
                    s[..cut].to_string()
                }
                2 => {
                    // Duplicate / conflicting keys & unknown variants.
                    format!(
                        r#"{{"type":"unknown_{i}","type":"heartbeat","session_id":{},"extra":[1,null,true]}}"#,
                        next()
                    )
                }
                _ => {
                    // Arbitrary ASCII/UTF-8 noise.
                    let len = next() as usize % 128;
                    (0..len)
                        .map(|_| char::from((next() % 95 + 32) as u8))
                        .collect()
                }
            };
            if let Ok(msg) = parse_signaling_frame(&candidate) {
                // Any accepted SignalingMessage must re-serialize cleanly.
                let re = serde_json::to_string(&msg).expect("re-serialize SignalingMessage");
                assert!(!re.is_empty());
            }
        }
    }
}
