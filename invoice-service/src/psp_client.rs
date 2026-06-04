use std::time::Duration;

#[derive(Clone)]
pub struct PspClient {
    http: reqwest::Client,
    base_url: String,
}

pub enum PspOutcome {
    Succeeded { psp_reference: String },
    Failed { code: String },
}

#[derive(Debug, thiserror::Error)]
pub enum PspError {
    #[error("PSP timed out")]
    Timeout,
    #[error("PSP network error: {0}")]
    Network(String),
}

impl PspClient {
    pub fn new(base_url: &str) -> Self {
        // 10-second timeout — tok_timeout sleeps 30 s, so we'll time out cleanly
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("failed to build reqwest client");
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    pub async fn charge(&self, card_token: &str) -> Result<PspOutcome, PspError> {
        let url = format!("{}/charge", self.base_url);

        let resp = self
            .http
            .post(&url)
            .json(&serde_json::json!({ "card_token": card_token }))
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    PspError::Timeout
                } else {
                    PspError::Network(e.to_string())
                }
            })?;

        if !resp.status().is_success() {
            return Err(PspError::Network(format!(
                "PSP returned status {}",
                resp.status()
            )));
        }

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| PspError::Network(e.to_string()))?;

        match body.get("status").and_then(|s| s.as_str()) {
            Some("succeeded") => {
                let psp_reference = body
                    .get("psp_reference")
                    .and_then(|r| r.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                Ok(PspOutcome::Succeeded { psp_reference })
            }
            Some("failed") => {
                let code = body
                    .get("code")
                    .and_then(|c| c.as_str())
                    .unwrap_or("card_declined")
                    .to_string();
                Ok(PspOutcome::Failed { code })
            }
            _ => Err(PspError::Network("Unexpected PSP response shape".into())),
        }
    }
}
