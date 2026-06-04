use async_trait::async_trait;
use axum::{
    extract::{FromRef, FromRequestParts},
    http::request::Parts,
};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{errors::AppError, AppState};

pub struct AuthedBusiness {
    pub business_id: Uuid,
}

#[async_trait]
impl<S> FromRequestParts<S> for AuthedBusiness
where
    S: Send + Sync,
    PgPool: axum::extract::FromRef<S>,
{
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let pool = PgPool::from_ref(state);

        let raw = parts
            .headers
            .get("Authorization")
            .ok_or(AppError::Unauthorized("Missing Authorization header"))?
            .to_str()
            .map_err(|_| AppError::Unauthorized("Invalid Authorization header"))?;

        let key = raw
            .strip_prefix("Bearer ")
            .ok_or(AppError::Unauthorized("Expected 'Bearer <key>'"))?
            .trim();

        // Length AND char-boundary check — slicing &key[..12] would panic
        // if byte 12 lands in the middle of a multi-byte UTF-8 sequence.
        if key.len() < 12 || !key.is_char_boundary(12) {
            return Err(AppError::Unauthorized("Invalid API key format"));
        }

        let prefix = &key[..12];

        // Runtime query — no DATABASE_URL needed at compile time
        let row = sqlx::query(
            "SELECT ak.key_hash, b.id AS business_id \
             FROM api_keys ak \
             JOIN businesses b ON ak.business_id = b.id \
             WHERE ak.key_prefix = $1 AND ak.revoked_at IS NULL",
        )
        .bind(prefix)
        .fetch_optional(&pool)
        .await
        .map_err(|_| AppError::Internal)?
        .ok_or(AppError::Unauthorized("Invalid API key"))?;

        let key_hash: String = sqlx::Row::try_get(&row, "key_hash")
            .map_err(|_| AppError::Internal)?;
        let business_id: Uuid = sqlx::Row::try_get(&row, "business_id")
            .map_err(|_| AppError::Internal)?;

        verify_key(key, &key_hash)?;

        Ok(AuthedBusiness { business_id })
    }
}

fn verify_key(raw: &str, hash: &str) -> Result<(), AppError> {
    use argon2::{Argon2, PasswordHash, PasswordVerifier};
    let parsed = PasswordHash::new(hash)
        .map_err(|_| AppError::Unauthorized("Invalid API key"))?;
    Argon2::default()
        .verify_password(raw.as_bytes(), &parsed)
        .map_err(|_| AppError::Unauthorized("Invalid API key"))
}

// ── Key generation ────────────────────────────────────────────────────────────

pub fn generate_api_key() -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!("dk_{}", URL_SAFE_NO_PAD.encode(bytes))
}

pub fn hash_api_key(raw: &str) -> String {
    use argon2::{
        password_hash::{rand_core::OsRng, SaltString},
        Argon2, PasswordHasher,
    };
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(raw.as_bytes(), &salt)
        .expect("argon2 hash failed")
        .to_string()
}

pub fn key_prefix(raw: &str) -> &str {
    &raw[..raw.len().min(12)]
}

impl axum::extract::FromRef<AppState> for PgPool {
    fn from_ref(state: &AppState) -> PgPool {
        state.db.clone()
    }
}
