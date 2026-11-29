use axum::{
    extract::{Json, State},
    http::{header::AUTHORIZATION, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
};
use serde::Deserialize;
use serde::Serialize;
use std::time::Duration;
use tracing::{info, instrument, warn};

use crate::{api::router::AppState, firmware_manager::FirmwareManager, notifier::Notifier};

#[derive(Debug, Deserialize)]
pub struct HarborWebhookPayload {
    #[serde(rename = "type")]
    pub event_type: String,
    pub occur_at: u64,
    pub operator: String,
    pub event_data: HarborEventData,
}

#[derive(Debug, Deserialize)]
pub struct HarborEventData {
    pub resources: Vec<HarborResource>,
    pub repository: HarborRepository,
}

#[derive(Debug, Deserialize)]
pub struct HarborResource {
    pub digest: String,
    pub tag: String,
    pub resource_url: String,
}

#[derive(Debug, Deserialize)]
pub struct HarborRepository {
    pub date_created: u64,
    pub name: String,
    pub namespace: String,
    pub repo_full_name: String,
    pub repo_type: String,
}

#[derive(Serialize)]
pub struct FirmwarePayload {
    version: String,
    size: usize,
}

/// Compares secrets without short-circuiting on the first differing byte.
fn secret_matches(provided: &[u8], expected: &[u8]) -> bool {
    provided.len() == expected.len()
        && provided
            .iter()
            .zip(expected)
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

#[instrument(skip(app, headers, payload), fields(event_type = %payload.event_type, operator = %payload.operator))]
pub async fn harbor_webhook_handler(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<HarborWebhookPayload>,
) -> impl IntoResponse {
    if let Some(secret) = &app.webhook_secret {
        let provided = headers
            .get(AUTHORIZATION)
            .map_or(&[][..], HeaderValue::as_bytes);
        if !secret_matches(provided, secret.as_bytes()) {
            warn!("Rejected Harbor webhook with missing or invalid Authorization header");
            return StatusCode::UNAUTHORIZED;
        }
    }

    info!("Received Harbor webhook");

    if payload.event_type != "PUSH_ARTIFACT" {
        warn!(event_type = %payload.event_type, "Ignoring non-push event");
        return StatusCode::OK;
    }

    if payload.event_data.resources.is_empty() {
        return StatusCode::OK;
    }

    // Acknowledge only after admitting the job, without waiting for the registry.
    if app
        .webhook_jobs
        .try_send(payload.event_data.repository.name)
        .is_ok()
    {
        StatusCode::OK
    } else {
        warn!("Harbor webhook queue is unavailable");
        StatusCode::SERVICE_UNAVAILABLE
    }
}

pub(crate) async fn process_push(
    manager: &FirmwareManager,
    notifier: Option<&Notifier>,
    device_id: String,
) {
    let fw = match manager.refresh_firmware(&device_id).await {
        Ok(fw) => fw,
        Err(error) => {
            warn!(device_id, error = ?error, "Failed to get firmware");
            return;
        }
    };

    let Some(notifier) = notifier else {
        return;
    };
    let payload_data = FirmwarePayload {
        version: fw.version.to_string(),
        size: fw.size,
    };
    match serde_json::to_vec(&payload_data) {
        Ok(bytes) => {
            match tokio::time::timeout(
                Duration::from_secs(2),
                notifier.publish(device_id.clone(), bytes),
            )
            .await
            {
                Ok(Ok(())) => info!(device_id, "Queued firmware notification"),
                Ok(Err(error)) => {
                    warn!(device_id, error = ?error, "Failed to queue MQTT notification");
                }
                Err(_) => warn!(device_id, "Timed out queuing MQTT notification"),
            }
        }
        Err(error) => warn!(device_id, error = ?error, "Failed to serialize firmware payload"),
    }
}
