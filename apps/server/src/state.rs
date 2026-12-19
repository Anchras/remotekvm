use crate::auth::workos::WorkOsClient;
use crate::config::Config;
use crate::db::Database;
use crate::util::RateLimiter;
use crate::websocket::SignalingState;

#[derive(Clone)]
pub enum AuthProvider {
    Anchras(std::sync::Arc<crate::auth::anchras::Anchras>),
    WorkOs(WorkOsClient),
}

#[derive(Clone)]
pub struct AppState {
    pub db: Database,
    pub provider: AuthProvider,
    pub config: Config,
    pub signaling: SignalingState,
    pub auth_rate_limiter: RateLimiter,
}
