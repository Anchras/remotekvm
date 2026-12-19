use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

pub mod anchras;
pub mod middleware;
pub mod routes;
pub mod workos;

/// JWT claims for our own session tokens.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String, // user UUID
    pub workos_user_id: String,
    pub email: String,
    pub iat: usize,
    pub exp: usize,
}

/// Create a JWT token for a user.
pub fn create_token(
    user_id: &str,
    workos_user_id: &str,
    email: &str,
    secret: &str,
    expiry_hours: i64,
) -> Result<String> {
    create_session(
        user_id,
        workos_user_id,
        email,
        secret,
        u64::try_from(expiry_hours)?
            .checked_mul(3600)
            .ok_or_else(|| anyhow::anyhow!("invalid session lifetime"))?,
    )
}

fn create_session(
    user_id: &str,
    workos_user_id: &str,
    email: &str,
    secret: &str,
    seconds: u64,
) -> Result<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as usize;
    let exp = now
        .checked_add(usize::try_from(seconds)?)
        .ok_or_else(|| anyhow::anyhow!("invalid session lifetime"))?;

    let claims = Claims {
        sub: user_id.to_string(),
        workos_user_id: workos_user_id.to_string(),
        email: email.to_string(),
        iat: now,
        exp,
    };

    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes())?,
    )?;

    Ok(token)
}

/// Validate a JWT token and return the claims.
pub fn validate_token(token: &str, secret: &str) -> Result<Claims> {
    let validation = jsonwebtoken::Validation {
        leeway: 0,
        ..Default::default()
    };
    let token_data = jsonwebtoken::decode::<Claims>(
        token,
        &jsonwebtoken::DecodingKey::from_secret(secret.as_bytes())?,
        &validation,
    )?;

    Ok(token_data.claims)
}

impl Claims {
    /// Parse the `sub` claim as a UUID.
    pub fn user_id(&self) -> anyhow::Result<uuid::Uuid> {
        uuid::Uuid::parse_str(&self.sub)
            .map_err(|e| anyhow::anyhow!("Invalid user ID in JWT claims: {}", e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_tokens_require_a_valid_numeric_expiry() -> Result<()> {
        let secret = uuid::Uuid::new_v4().simple().to_string();
        let key = jsonwebtoken::EncodingKey::from_secret(secret.as_bytes())?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let mut claims = json!({
            "sub": uuid::Uuid::new_v4(),
            "workos_user_id": "test-user",
            "email": "test@example.invalid",
            "iat": now - 3600,
            "exp": now + 3600,
        });
        let sign = |claims: &serde_json::Value| {
            jsonwebtoken::encode(&jsonwebtoken::Header::default(), claims, &key)
        };
        validate_token(&sign(&claims)?, &secret)?;

        for expiry in [
            json!(now - 600),
            json!((now + 3600).to_string()),
            json!(null),
        ] {
            claims["exp"] = expiry;
            assert!(validate_token(&sign(&claims)?, &secret).is_err());
        }
        claims.as_object_mut().unwrap().remove("exp");
        assert!(validate_token(&sign(&claims)?, &secret).is_err());
        Ok(())
    }
}
