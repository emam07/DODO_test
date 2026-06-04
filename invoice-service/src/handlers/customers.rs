use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{auth::AuthedBusiness, errors::AppError, models::Customer};

#[derive(Deserialize)]
pub struct CreateCustomerBody {
    pub name: String,
    pub email: String,
}

pub async fn create(
    State(pool): State<PgPool>,
    auth: AuthedBusiness,
    Json(body): Json<CreateCustomerBody>,
) -> Result<(StatusCode, Json<Customer>), AppError> {
    if body.name.trim().is_empty() {
        return Err(AppError::BadRequest("name is required".into()));
    }
    if body.email.trim().is_empty() {
        return Err(AppError::BadRequest("email is required".into()));
    }

    let customer = sqlx::query_as::<_, Customer>(
        "INSERT INTO customers (id, business_id, name, email) \
         VALUES ($1, $2, $3, $4) \
         RETURNING id, business_id, name, email, created_at",
    )
    .bind(Uuid::now_v7())
    .bind(auth.business_id)
    .bind(body.name.trim())
    .bind(body.email.trim().to_lowercase())
    .fetch_one(&pool)
    .await
    .map_err(|e| {
        if let sqlx::Error::Database(ref db) = e {
            if db.constraint() == Some("customers_business_id_email_key") {
                return AppError::Conflict(format!(
                    "A customer with email '{}' already exists.",
                    body.email
                ));
            }
        }
        AppError::Database(e)
    })?;

    Ok((StatusCode::CREATED, Json(customer)))
}

pub async fn get(
    State(pool): State<PgPool>,
    auth: AuthedBusiness,
    Path(id): Path<Uuid>,
) -> Result<Json<Customer>, AppError> {
    let customer = sqlx::query_as::<_, Customer>(
        "SELECT id, business_id, name, email, created_at \
         FROM customers WHERE id = $1 AND business_id = $2",
    )
    .bind(id)
    .bind(auth.business_id)
    .fetch_optional(&pool)
    .await?
    .ok_or(AppError::NotFound)?;

    Ok(Json(customer))
}

pub async fn list(
    State(pool): State<PgPool>,
    auth: AuthedBusiness,
) -> Result<Json<Vec<Customer>>, AppError> {
    let customers = sqlx::query_as::<_, Customer>(
        "SELECT id, business_id, name, email, created_at \
         FROM customers WHERE business_id = $1 ORDER BY created_at DESC",
    )
    .bind(auth.business_id)
    .fetch_all(&pool)
    .await?;

    Ok(Json(customers))
}
