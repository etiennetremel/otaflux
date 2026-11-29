use axum::{
    extract::{Query, State},
    http::{header::CONTENT_TYPE, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use std::sync::Arc;
use tracing::{instrument, warn};

use crate::firmware_manager::{FirmwareError, FirmwareManager};

#[derive(Deserialize)]
pub struct DeviceParams {
    device: Option<String>,
}

fn firmware_error(device: &str, error: FirmwareError) -> Response {
    match error {
        FirmwareError::InvalidDevice => {
            (StatusCode::BAD_REQUEST, "Invalid device identifier").into_response()
        }
        FirmwareError::NotFound => (
            StatusCode::NOT_FOUND,
            format!("No firmware for device '{device}'"),
        )
            .into_response(),
        FirmwareError::Upstream(cause) => {
            warn!(device, error = ?cause, "Failed to fetch firmware");
            (StatusCode::BAD_GATEWAY, "Failed to fetch firmware").into_response()
        }
    }
}

const MISSING_DEVICE: (StatusCode, &str) = (
    StatusCode::BAD_REQUEST,
    "Missing required query parameter: 'device'",
);

/// Returns the firmware version, CRC32, and size for the specified device.
#[instrument(skip(manager, params))]
pub async fn version_handler(
    State(manager): State<Arc<FirmwareManager>>,
    Query(params): Query<DeviceParams>,
) -> Response {
    let Some(device) = params.device.filter(|d| !d.is_empty()) else {
        return MISSING_DEVICE.into_response();
    };

    match manager.get_firmware(&device).await {
        Ok(fw) => format!("{}\n{}\n{}", fw.version, fw.crc, fw.size).into_response(),
        Err(error) => firmware_error(&device, error),
    }
}

/// Returns the firmware binary for the specified device.
#[instrument(skip(manager, params))]
pub async fn firmware_handler(
    State(manager): State<Arc<FirmwareManager>>,
    Query(params): Query<DeviceParams>,
) -> Response {
    let Some(device) = params.device.filter(|d| !d.is_empty()) else {
        return MISSING_DEVICE.into_response();
    };

    match manager.get_firmware(&device).await {
        Ok(fw) => (
            [(CONTENT_TYPE, "application/octet-stream")],
            fw.binary.clone(),
        )
            .into_response(),
        Err(error) => firmware_error(&device, error),
    }
}

/// Returns 200 OK if the server is healthy.
pub async fn health_handler() -> impl IntoResponse {
    StatusCode::OK
}
