//! Anchras Product Sign-In for the native client's loopback flow.
//! The coordination server is the confidential client. The browser only sees
//! an opaque state value. The PKCE verifier never leaves the server until exchange.
use super::routes::{accept_pending_invites, LoginQuery};
use crate::{error::ApiError, state::AppState};
use anyhow::{ensure, Context, Result};
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue},
    response::{IntoResponse, Redirect, Response},
};
use jsonwebtoken::{decode, decode_header, jwk::JwkSet, Algorithm, DecodingKey, Validation};
use oauth2::{CsrfToken, PkceCodeChallenge, PkceCodeVerifier};
use reqwest::{Client, Url};
use serde::Deserialize;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use uuid::Uuid;

const LOGIN_TTL: Duration = Duration::from_secs(600);
const MAX_PENDING: usize = 2048;

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
}

struct Login {
    created: Instant,
    browser: CsrfToken,
    nonce: CsrfToken,
    verifier: PkceCodeVerifier,
    redirect: Url,
}

pub struct Anchras {
    http: Client,
    metadata: Discovery,
    client_id: String,
    secret: String,
    callback: String,
    pending: Mutex<HashMap<String, Login>>,
    keys: Mutex<Option<(Instant, JwkSet)>>,
}

#[derive(Deserialize)]
pub struct Callback {
    state: String,
    iss: String,
    code: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    id_token: String,
    expires_in: u64,
}

#[derive(Deserialize)]
struct Identity {
    sub: Uuid,
    azp: String,
    nonce: String,
    email: String,
    email_verified: bool,
    name: Option<String>,
    picture: Option<String>,
    iat: u64,
}

fn trusted_url(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    ensure!(
        url.scheme() == "https"
            || (url.scheme() == "http"
                && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))),
        "Anchras requires HTTPS outside loopback"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
        "invalid account endpoint"
    );
    Ok(url)
}

impl Anchras {
    pub async fn discover(
        issuer: &str,
        client_id: String,
        secret: String,
        base: &str,
    ) -> Result<Self> {
        ensure!(
            !client_id.is_empty() && !secret.is_empty(),
            "missing Anchras client credentials"
        );
        let issuer_url = trusted_url(issuer)?;
        let callback = format!("{}/auth/anchras/callback", base.trim_end_matches('/'));
        ensure!(
            trusted_url(&callback)?.query().is_none(),
            "invalid PUBLIC_BASE_URL"
        );
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(12))
            .build()?;
        let metadata: Discovery = http
            .get(format!("{issuer}/.well-known/openid-configuration"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(metadata.issuer == issuer, "unexpected account issuer");
        trusted_url(&metadata.authorization_endpoint)?;
        for url in [&metadata.token_endpoint, &metadata.jwks_uri] {
            ensure!(
                trusted_url(url)?.origin() == issuer_url.origin(),
                "unexpected account endpoint origin"
            );
        }
        Ok(Self {
            http,
            metadata,
            client_id,
            secret,
            callback,
            pending: Mutex::default(),
            keys: Mutex::default(),
        })
    }

    fn cookie_name(&self) -> &'static str {
        if self.callback.starts_with("https://") {
            "__Host-rkvm-login"
        } else {
            "rkvm-login"
        }
    }

    fn redirect(&self, url: &Url, cookie: &str, age: u64) -> Response {
        let secure = if self.callback.starts_with("https://") {
            "; Secure"
        } else {
            ""
        };
        let mut response = Redirect::temporary(url.as_str()).into_response();
        let headers = response.headers_mut();
        headers.insert(
            header::SET_COOKIE,
            HeaderValue::from_str(&format!(
                "{}={cookie}; HttpOnly; SameSite=Lax; Path=/; Max-Age={age}{secure}",
                self.cookie_name()
            ))
            .expect("base64url cookie"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
        response
    }

    async fn verification_key(&self, kid: &str) -> Result<DecodingKey> {
        let mut cached = self.keys.lock().await;
        if let Some((expires, keys)) = &*cached {
            if *expires > Instant::now() {
                if let Some(key) = keys.find(kid) {
                    return Ok(DecodingKey::from_jwk(key)?);
                }
            }
        }
        let response = self
            .http
            .get(&self.metadata.jwks_uri)
            .send()
            .await?
            .error_for_status()?;
        let max_age = response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').find_map(|s| s.trim().strip_prefix("max-age=")))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
            .min(3600);
        let keys: JwkSet = response.json().await?;
        let key = DecodingKey::from_jwk(keys.find(kid).context("unknown signing key")?)?;
        *cached = Some((Instant::now() + Duration::from_secs(max_age), keys));
        Ok(key)
    }

    async fn exchange(&self, code: &str, login: &Login) -> Result<(Identity, u64)> {
        let response: TokenResponse = self
            .http
            .post(&self.metadata.token_endpoint)
            .basic_auth(&self.client_id, Some(&self.secret))
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", self.callback.as_str()),
                ("code_verifier", login.verifier.secret()),
            ])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let header = decode_header(&response.id_token)?;
        ensure!(
            header.alg == Algorithm::RS256,
            "unexpected ID token algorithm"
        );
        let key = self
            .verification_key(&header.kid.context("missing signing key id")?)
            .await?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_required_spec_claims(&["sub", "iss", "aud", "exp"]);
        validation.set_issuer(&[&self.metadata.issuer]);
        validation.set_audience(&[&self.client_id]);
        validation.leeway = 0;
        let id = decode::<Identity>(&response.id_token, &key, &validation)?.claims;
        let now = jsonwebtoken::get_current_timestamp();
        ensure!(
            id.azp == self.client_id
                && id.nonce == *login.nonce.secret()
                && id.email_verified
                && !id.email.is_empty()
                && id.iat <= now + 60
                && response.expires_in > 0,
            "invalid Anchras identity"
        );
        Ok((id, response.expires_in.min(900)))
    }
}

pub async fn start(
    State(state): State<Arc<AppState>>,
    Query(query): Query<LoginQuery>,
) -> Result<Response, ApiError> {
    let crate::state::AuthProvider::Anchras(provider) = &state.provider else {
        return Err(ApiError::Unauthorized);
    };
    let redirect = query
        .redirect_uri
        .and_then(|uri| Url::parse(&uri).ok())
        .filter(|url| {
            url.scheme() == "http"
                && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_some_and(|p| p > 0)
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/callback"
        })
        .ok_or_else(|| ApiError::BadRequest("invalid native callback".into()))?;
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let state = CsrfToken::new_random();
    let login = Login {
        created: Instant::now(),
        browser: CsrfToken::new_random(),
        nonce: CsrfToken::new_random(),
        verifier,
        redirect,
    };
    let mut url =
        Url::parse(&provider.metadata.authorization_endpoint).expect("validated discovery");
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("scope", "openid profile email"),
        ("client_id", &provider.client_id),
        ("redirect_uri", &provider.callback),
        ("state", state.secret()),
        ("nonce", login.nonce.secret()),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
    ]);
    let mut pending = provider.pending.lock().await;
    pending.retain(|_, entry| entry.created.elapsed() < LOGIN_TTL);
    // Evict the oldest pending login rather than globally locking out legitimate
    // users when unauthenticated callers saturate MAX_PENDING.
    while pending.len() >= MAX_PENDING {
        let oldest = pending
            .iter()
            .min_by_key(|(_, entry)| entry.created)
            .map(|(k, _)| k.clone());
        match oldest {
            Some(key) => {
                pending.remove(&key);
            }
            None => break,
        }
    }
    let response = provider.redirect(&url, login.browser.secret(), LOGIN_TTL.as_secs());
    pending.insert(state.secret().clone(), login);
    Ok(response)
}

pub async fn callback(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<Callback>,
) -> Result<Response, ApiError> {
    let crate::state::AuthProvider::Anchras(provider) = &state.provider else {
        return Err(ApiError::Unauthorized);
    };
    let cookie = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(';'))
        .filter_map(|p| p.trim().split_once('='))
        .find(|(k, _)| *k == provider.cookie_name())
        .map(|(_, value)| value)
        .ok_or(ApiError::Unauthorized)?;
    let login = {
        let mut pending = provider.pending.lock().await;
        let entry = pending.get(&query.state).ok_or(ApiError::Unauthorized)?;
        if entry.created.elapsed() >= LOGIN_TTL
            || cookie != entry.browser.secret()
            || query.iss != provider.metadata.issuer
        {
            return Err(ApiError::Unauthorized);
        }
        pending.remove(&query.state).ok_or(ApiError::Unauthorized)?
    };
    let mut target = login.redirect.clone();
    if query.error.is_some() {
        target
            .query_pairs_mut()
            .append_pair("error", "access_denied");
    } else {
        let (id, ttl) = provider
            .exchange(&query.code.ok_or(ApiError::Unauthorized)?, &login)
            .await
            .map_err(|_| ApiError::Unauthorized)?;
        // The legacy column holds the stable external subject. Do not link by
        // email or grant RemoteKVM roles from the console's administrator role.
        let subject = format!("anchras:{}", id.sub);
        let user: Uuid = sqlx::query_scalar(
            "INSERT INTO users (workos_user_id,email,first_name,avatar_url) VALUES ($1,$2,$3,$4)
             ON CONFLICT (workos_user_id) DO UPDATE SET email=EXCLUDED.email,
             first_name=EXCLUDED.first_name, avatar_url=EXCLUDED.avatar_url, updated_at=NOW() RETURNING id"
        ).bind(&subject).bind(&id.email).bind(id.name).bind(id.picture).fetch_one(state.db.pool()).await?;
        accept_pending_invites(&state.db, &user, &id.email).await?;
        let token = super::create_session(
            &user.to_string(),
            &subject,
            &id.email,
            &state.config.jwt_secret,
            ttl,
        )
        .map_err(|_| ApiError::Internal("session signing failed".into()))?;
        target.query_pairs_mut().append_pair("token", &token);
    }
    Ok(provider.redirect(&target, "", 0))
}
