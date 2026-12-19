use anyhow::{ensure, Result};

pub const HOSTED_SERVER: &str = "https://remotekvm.anchras.com";

pub struct Config {
    pub server_url: String,
    pub api_url: String,
    /// Base WebSocket URL for the signaling client (e.g. `ws://localhost:8080`).
    pub ws_url: String,
    /// Use `remotekvm://auth` instead of a loopback callback for browser auth.
    pub use_deep_link_auth: bool,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let server_url =
            std::env::var("RKVM_SERVER_URL").unwrap_or_else(|_| HOSTED_SERVER.to_string());
        let use_deep_link_auth = matches!(
            std::env::var("RKVM_AUTH_REDIRECT")
                .unwrap_or_else(|_| "loopback".to_string())
                .to_ascii_lowercase()
                .as_str(),
            "deeplink" | "deep-link" | "protocol" | "remotekvm"
        );

        Self::for_server(&server_url, use_deep_link_auth)
    }

    pub fn for_server(server: &str, use_deep_link_auth: bool) -> Result<Self> {
        let url = url::Url::parse(server.trim())?;
        ensure!(
            matches!(url.scheme(), "https" | "http")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "Enter an HTTP or HTTPS server URL without credentials, query or fragment"
        );
        let server_url = url.as_str().trim_end_matches('/').to_owned();
        let api_url = format!("{server_url}/api");
        let ws_url = server_url.replacen("http", "ws", 1);
        Ok(Config {
            use_deep_link_auth: use_deep_link_auth && server_url != HOSTED_SERVER,
            server_url,
            api_url,
            ws_url,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_follow_the_selected_server() {
        let hosted = Config::for_server(&format!("{HOSTED_SERVER}/"), true).unwrap();
        assert_eq!(hosted.api_url, "https://remotekvm.anchras.com/api");
        assert_eq!(hosted.ws_url, "wss://remotekvm.anchras.com");
        assert!(!hosted.use_deep_link_auth);
        let local = Config::for_server("http://127.0.0.1:8080/", false).unwrap();
        assert_eq!(local.ws_url, "ws://127.0.0.1:8080");
        assert!(Config::for_server("file:///bad", false).is_err());
    }
}
