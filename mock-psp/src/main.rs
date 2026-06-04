use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use tokio::time::{sleep, Duration};
use uuid::Uuid;

#[derive(Deserialize)]
struct ChargeRequest {
    card_token: String,
}

#[derive(Serialize)]
struct ChargeResponse {
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    psp_reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
}

async fn charge(Json(req): Json<ChargeRequest>) -> Response {
    match req.card_token.as_str() {
        "tok_success" => {
            sleep(Duration::from_millis(100)).await;
            Json(ChargeResponse {
                status: "succeeded".into(),
                psp_reference: Some(Uuid::new_v4().to_string()),
                code: None,
            })
            .into_response()
        }
        "tok_insufficient_funds" => {
            sleep(Duration::from_millis(100)).await;
            Json(ChargeResponse {
                status: "failed".into(),
                psp_reference: None,
                code: Some("insufficient_funds".into()),
            })
            .into_response()
        }
        "tok_card_declined" => {
            sleep(Duration::from_millis(100)).await;
            Json(ChargeResponse {
                status: "failed".into(),
                psp_reference: None,
                code: Some("card_declined".into()),
            })
            .into_response()
        }
        "tok_timeout" => {
            // Sleeps 30 s — the invoice-service must time out before this resolves
            sleep(Duration::from_secs(30)).await;
            Json(ChargeResponse {
                status: "succeeded".into(),
                psp_reference: Some(Uuid::new_v4().to_string()),
                code: None,
            })
            .into_response()
        }
        "tok_network_error" => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        _ => {
            sleep(Duration::from_millis(100)).await;
            Json(ChargeResponse {
                status: "failed".into(),
                psp_reference: None,
                code: Some("unknown_token".into()),
            })
            .into_response()
        }
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let port: u16 = std::env::var("PORT")
        .unwrap_or_else(|_| "3001".into())
        .parse()
        .expect("PORT must be a number");

    let app = Router::new().route("/charge", post(charge));

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("mock-psp listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
