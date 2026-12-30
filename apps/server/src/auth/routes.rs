use axum::{
    extract::{Query, State},
    response::{IntoResponse, Json, Redirect, Response},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::auth::create_token;
use crate::auth::workos::WorkOsOrganizationMembership;
use crate::db::Database;
use crate::error::ApiError;
use crate::state::AppState;

/// `GET /auth/login?redirect_uri=<loopback>` — begin the AuthKit login.
///
/// Native clients bind a loopback HTTP server and pass its URL as
/// `redirect_uri`. We carry that through the OAuth `state` parameter and
/// redirect the browser to the WorkOS AuthKit authorization endpoint. After the
/// user authenticates, WorkOS calls our `/auth/workos/callback`, which mints a
/// JWT and redirects the browser back to the loopback `redirect_uri`.
pub async fn login_init(
    State(state): State<Arc<AppState>>,
    Query(params): Query<LoginQuery>,
) -> Result<Redirect, ApiError> {
    let redirect_uri = params
        .redirect_uri
        .ok_or_else(|| ApiError::BadRequest("Missing redirect_uri".to_string()))?;

    // Only ever hand a freshly-minted token back to a loopback address. This
    // prevents the login endpoint from being abused as an open redirector that
    // leaks session tokens to an attacker-controlled host.
    if !is_loopback_redirect(&redirect_uri) {
        return Err(ApiError::BadRequest(
            "redirect_uri must be a loopback address".to_string(),
        ));
    }

    // Sign the redirect target into the OAuth `state` (short-lived JWT). The
    // callback only trusts a `state` we minted, which prevents a forged
    // callback from steering the token to an attacker-chosen (even loopback)
    // port without the user having started login here.
    let signed_state = encode_state(&redirect_uri, &state.config.jwt_secret)
        .map_err(|e| ApiError::Internal(format!("failed to sign state: {e}")))?;

    let server_callback = format!("{}/auth/workos/callback", state.config.public_base_url);
    let authorize_url = format!(
        "{base}/user_management/authorize?response_type=code&provider=authkit&client_id={client}&redirect_uri={redirect}&state={st}",
        base = state.config.workos_api_base,
        client = percent_encode(&state.config.workos_client_id),
        redirect = percent_encode(&server_callback),
        st = percent_encode(&signed_state),
    );

    Ok(Redirect::temporary(&authorize_url))
}

/// `GET /auth/workos/callback` — WorkOS calls this with an authorization `code`.
///
/// If a `state` (the original loopback `redirect_uri`) is present, redirect the
/// browser back to it with the freshly-minted token. Otherwise return the
/// session JSON directly (useful for non-browser / API callers).
pub async fn workos_callback(
    State(state): State<Arc<AppState>>,
    Query(params): Query<CallbackQuery>,
) -> Result<Response, ApiError> {
    let code = params
        .code
        .ok_or_else(|| ApiError::BadRequest("Missing authorization code".to_string()))?;

    // Exchange code with WorkOS
    let crate::state::AuthProvider::WorkOs(workos) = &state.provider else {
        return Err(ApiError::Unauthorized);
    };
    let profile = workos
        .authenticate_with_code(&code)
        .await
        .map_err(|e| ApiError::Internal(format!("WorkOS authentication failed: {}", e)))?;

    // Upsert user in database
    let user = upsert_user(&state.db, &profile).await?;

    // Upsert organizations
    for org_membership in &profile.organizations {
        upsert_organization(&state.db, org_membership).await?;
        upsert_membership(&state.db, &user.id, org_membership).await?;
    }
    accept_pending_invites(&state.db, &user.id, &profile.email).await?;

    // Create JWT session
    let token = create_token(
        &user.id.to_string(),
        &profile.id,
        &profile.email,
        &state.config.jwt_secret,
        state.config.jwt_expiry_hours,
    )
    .map_err(|e| ApiError::Internal(format!("Failed to create JWT: {}", e)))?;

    // If the native loopback flow carried a (signed) redirect target, send the
    // token there. We only honor a `state` we issued in `login_init`.
    if let Some(state_param) = params.state {
        let redirect_uri = decode_state(&state_param, &state.config.jwt_secret)
            .map_err(|_| ApiError::BadRequest("invalid or expired state".to_string()))?;
        // Defense in depth: re-validate the decoded target is still loopback.
        if !is_loopback_redirect(&redirect_uri) {
            return Err(ApiError::BadRequest(
                "state redirect_uri must be a loopback address".to_string(),
            ));
        }
        let sep = if redirect_uri.contains('?') { '&' } else { '?' };
        let location = format!("{redirect_uri}{sep}token={}", percent_encode(&token));
        return Ok(Redirect::temporary(&location).into_response());
    }

    let body = AuthResponse {
        token,
        user: UserResponse {
            id: user.id.to_string(),
            workos_user_id: profile.id,
            email: profile.email,
            first_name: profile.first_name,
            last_name: profile.last_name,
            avatar_url: profile.profile_picture_url,
            organizations: profile
                .organizations
                .into_iter()
                .map(|o| {
                    let name = o.organization.name;
                    OrganizationResponse {
                        id: o.organization.id.clone(),
                        workos_org_id: o.organization.id,
                        slug: slugify(&name),
                        name,
                        role: o
                            .role
                            .map(|r| r.slug)
                            .unwrap_or_else(|| "member".to_string()),
                    }
                })
                .collect(),
        },
    };
    Ok(Json(body).into_response())
}

#[derive(Debug, Deserialize)]
pub struct LoginQuery {
    pub redirect_uri: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    /// Carries the native client's loopback `redirect_uri` through the OAuth flow.
    pub state: Option<String>,
}

/// Whether `uri` is an `http` URL pointing at the loopback interface.
///
/// We accept only literal loopback IPs — not `localhost`, which is resolved by
/// the user's OS resolver and could be shadowed by adversarial DNS, defeating
/// the open-redirect guard. Parsed via `reqwest::Url` so userinfo tricks like
/// `http://127.0.0.1:80@evil.com/steal`, backslashes, fragments, control chars,
/// and out-of-range ports are strictly rejected.
fn is_loopback_redirect(uri: &str) -> bool {
    if uri.is_empty()
        || uri.len() > 2048
        || uri.contains('\\')
        || uri.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(uri) else {
        return false;
    };
    url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none_or(|p| p > 0)
        && url.fragment().is_none()
}

/// Claims for the short-lived signed OAuth `state` token.
#[derive(Debug, Serialize, Deserialize)]
struct StateClaims {
    redirect_uri: String,
    exp: usize,
}

/// How long a login `state` token stays valid.
const STATE_TTL_SECS: u64 = 600;

/// Sign the loopback `redirect_uri` into a short-lived JWT used as OAuth `state`.
fn encode_state(redirect_uri: &str, secret: &str) -> anyhow::Result<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let claims = StateClaims {
        redirect_uri: redirect_uri.to_string(),
        exp: (now + STATE_TTL_SECS) as usize,
    };
    Ok(jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes())?,
    )?)
}

/// Verify a `state` token (signature + expiry) and recover the `redirect_uri`.
fn decode_state(state: &str, secret: &str) -> anyhow::Result<String> {
    let data = jsonwebtoken::decode::<StateClaims>(
        state,
        &jsonwebtoken::DecodingKey::from_secret(secret.as_bytes())?,
        &jsonwebtoken::Validation::default(),
    )?;
    Ok(data.claims.redirect_uri)
}

/// Minimal RFC 3986 percent-encoding for query-parameter values.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[derive(Debug, Serialize)]
pub struct AuthResponse {
    pub token: String,
    pub user: UserResponse,
}

#[derive(Debug, Serialize)]
pub struct UserResponse {
    pub id: String,
    pub workos_user_id: String,
    pub email: String,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub avatar_url: Option<String>,
    pub organizations: Vec<OrganizationResponse>,
}

#[derive(Debug, Serialize)]
pub struct OrganizationResponse {
    pub id: String,
    pub workos_org_id: String,
    pub name: String,
    pub slug: String,
    pub role: String,
}

// --- Database helpers ---

async fn upsert_user(
    db: &Database,
    profile: &crate::auth::workos::WorkOsUserProfile,
) -> Result<UserRow, ApiError> {
    let user = sqlx::query_as::<_, UserRow>(
        r#"
        INSERT INTO users (workos_user_id, email, first_name, last_name, avatar_url)
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (workos_user_id) DO UPDATE SET
            email = EXCLUDED.email,
            first_name = EXCLUDED.first_name,
            last_name = EXCLUDED.last_name,
            avatar_url = EXCLUDED.avatar_url,
            updated_at = NOW()
        RETURNING id
        "#,
    )
    .bind(&profile.id)
    .bind(&profile.email)
    .bind(&profile.first_name)
    .bind(&profile.last_name)
    .bind(&profile.profile_picture_url)
    .fetch_one(db.pool())
    .await?;

    Ok(user)
}

async fn upsert_organization(
    db: &Database,
    membership: &WorkOsOrganizationMembership,
) -> Result<(), ApiError> {
    let base_slug = slugify(&membership.organization.name);
    let suffix: String = membership
        .organization
        .id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .rev()
        .take(8)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>()
        .to_lowercase();
    let disambiguated_slug = if suffix.is_empty() {
        base_slug.clone()
    } else {
        format!("{base_slug}-{suffix}")
    };

    let insert = sqlx::query(
        r#"
        INSERT INTO organizations (workos_org_id, name, slug)
        VALUES ($1, $2, $3)
        ON CONFLICT (workos_org_id) DO UPDATE SET
            name = EXCLUDED.name
        "#,
    )
    .bind(&membership.organization.id)
    .bind(&membership.organization.name)
    .bind(&base_slug)
    .execute(db.pool())
    .await;

    if let Err(err) = insert {
        let is_unique_violation = matches!(
            &err,
            sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some("23505")
        );
        if is_unique_violation && disambiguated_slug != base_slug {
            sqlx::query(
                r#"
                INSERT INTO organizations (workos_org_id, name, slug)
                VALUES ($1, $2, $3)
                ON CONFLICT (workos_org_id) DO UPDATE SET
                    name = EXCLUDED.name
                "#,
            )
            .bind(&membership.organization.id)
            .bind(&membership.organization.name)
            .bind(&disambiguated_slug)
            .execute(db.pool())
            .await?;
        } else {
            return Err(err.into());
        }
    }

    Ok(())
}

fn normalize_workos_role(raw: Option<&str>) -> &'static str {
    match raw {
        Some("owner") => "owner",
        Some("admin") => "admin",
        _ => "member",
    }
}

async fn upsert_membership(
    db: &Database,
    user_id: &uuid::Uuid,
    membership: &WorkOsOrganizationMembership,
) -> Result<(), ApiError> {
    let role = normalize_workos_role(membership.role.as_ref().map(|r| r.slug.as_str()));

    sqlx::query(
        r#"
        INSERT INTO organization_members (organization_id, user_id, role)
        SELECT o.id, $1, $2
        FROM organizations o
        WHERE o.workos_org_id = $3
        ON CONFLICT (organization_id, user_id) DO UPDATE SET
            role = EXCLUDED.role
        "#,
    )
    .bind(user_id)
    .bind(role)
    .bind(&membership.organization.id)
    .execute(db.pool())
    .await?;

    Ok(())
}

pub(super) async fn accept_pending_invites(
    db: &Database,
    user_id: &uuid::Uuid,
    email: &str,
) -> Result<(), ApiError> {
    sqlx::query(
        r#"
        WITH accepted AS (
            UPDATE organization_invites
            SET accepted_at = NOW()
            WHERE lower(email) = lower($2)
              AND accepted_at IS NULL
            RETURNING organization_id, role
        )
        INSERT INTO organization_members (organization_id, user_id, role)
        SELECT organization_id, $1, role
        FROM accepted
        ON CONFLICT (organization_id, user_id) DO UPDATE SET
            role = EXCLUDED.role
        "#,
    )
    .bind(user_id)
    .bind(email)
    .execute(db.pool())
    .await?;

    Ok(())
}

fn slugify(name: &str) -> String {
    name.to_lowercase()
        .replace(' ', "-")
        .replace(|c: char| !c.is_alphanumeric() && c != '-', "")
}

#[derive(sqlx::FromRow)]
struct UserRow {
    id: uuid::Uuid,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_redirect_rejects_userinfo_backslash_port_and_fragment_bypasses() {
        for ok in [
            "http://127.0.0.1:9999/callback",
            "http://127.0.0.1/callback",
            "http://[::1]:9999/callback",
            "http://[::1]/callback",
            "http://127.0.0.1:54321/cb?foo=bar",
        ] {
            assert!(is_loopback_redirect(ok), "expected valid loopback: {ok}");
        }

        for bad in [
            "http://127.0.0.1:80@evil.com/steal",
            "http://127.0.0.1:@evil.com/steal",
            "http://[::1]:80@evil.com/steal",
            "http://user:pass@127.0.0.1:9999/callback",
            "http://127.0.0.1:\\evil.com",
            "http://127.0.0.1\\@evil.com/callback",
            "http://127.0.0.1:0/callback",
            "http://127.0.0.1:99999/callback",
            "http://127.0.0.1:notaport/callback",
            "http://127.0.0.1:9999/callback#frag",
            "http://127.0.0.1:9999/callback\r\nLocation: https://evil.com",
            "http://127.0.0.1:9999/callback\t",
            "https://127.0.0.1:9999/callback",
            "http://localhost:9999/callback",
            "http://127.0.0.2:9999/callback",
            "http://[::ffff:127.0.0.1]:9999/callback",
            "http://0.0.0.0:9999/callback",
            "javascript:alert(1)",
            "//127.0.0.1:9999/callback",
            "",
        ] {
            assert!(!is_loopback_redirect(bad), "expected rejection: {bad:?}");
        }
    }

    #[test]
    fn fuzz_loopback_redirect_validator_2000_adversarial_inputs() {
        let mut seed: u64 = 0x1234_5678_9abc_def0;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let parts = [
            "http://",
            "https://",
            "//",
            "127.0.0.1",
            "[::1]",
            "localhost",
            "evil.com",
            ":80",
            ":0",
            ":99999",
            ":",
            "@",
            "\\",
            "/",
            "?",
            "#",
            "%40",
            "%2f",
            "\r\n",
            "\t",
            " ",
            "callback",
            "user:pass@",
        ];

        for _ in 0..2000 {
            let count = 1 + (next() as usize % 7);
            let mut candidate = String::new();
            for _ in 0..count {
                candidate.push_str(parts[next() as usize % parts.len()]);
            }
            if is_loopback_redirect(&candidate) {
                let parsed = reqwest::Url::parse(&candidate)
                    .expect("accepted redirect must parse via WHATWG Url");
                assert_eq!(parsed.scheme(), "http", "bad scheme for {candidate:?}");
                assert!(
                    matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]")),
                    "cross-host open redirect bypass for {candidate:?} -> {:?}",
                    parsed.host_str()
                );
                assert!(parsed.username().is_empty(), "userinfo in {candidate:?}");
                assert!(parsed.password().is_none(), "password in {candidate:?}");
                assert!(parsed.fragment().is_none(), "fragment in {candidate:?}");
                assert!(
                    !candidate.contains('\\') && !candidate.bytes().any(|b| b <= 0x20 || b == 0x7f),
                    "unsafe raw char in {candidate:?}"
                );
                let sep = if candidate.contains('?') { '&' } else { '?' };
                let final_loc = format!("{candidate}{sep}token=jwt.payload.sig");
                let final_url =
                    reqwest::Url::parse(&final_loc).expect("final redirect location must parse");
                assert!(
                    matches!(final_url.host_str(), Some("127.0.0.1" | "[::1]")),
                    "token exfiltration redirect for {candidate:?} -> {final_loc:?}"
                );
            }
        }
    }

    #[test]
    fn workos_roles_are_normalized_to_db_constraint_values() {
        assert_eq!(normalize_workos_role(Some("owner")), "owner");
        assert_eq!(normalize_workos_role(Some("admin")), "admin");
        assert_eq!(normalize_workos_role(Some("member")), "member");
        assert_eq!(
            normalize_workos_role(Some("custom-enterprise-role")),
            "member"
        );
        assert_eq!(normalize_workos_role(None), "member");
    }
}
