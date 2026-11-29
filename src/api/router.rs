use axum::{
    extract::FromRef,
    middleware,
    routing::{get, post},
    Router,
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::Arc,
};
use tokio::{sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;
use tower_http::trace::TraceLayer;
use tracing::{error, Instrument};

use crate::api::endpoints::{firmware_handler, health_handler, version_handler};
use crate::api::webhooks::harbor::{harbor_webhook_handler, process_push};
use crate::firmware_manager::FirmwareManager;
use crate::metrics::middleware::track_metrics;
use crate::notifier::Notifier;

#[derive(Clone)]
pub struct AppState {
    pub firmware_manager: Arc<FirmwareManager>,
    pub(crate) webhook_jobs: mpsc::Sender<String>,
    /// Expected `Authorization` header value for webhooks; `None` disables the check.
    pub webhook_secret: Option<Arc<str>>,
}

impl FromRef<AppState> for Arc<FirmwareManager> {
    fn from_ref(app_state: &AppState) -> Self {
        app_state.firmware_manager.clone()
    }
}

const WEBHOOK_QUEUE_CAPACITY: usize = 16;
/// Maximum number of devices refreshed concurrently by the webhook worker.
const WEBHOOK_CONCURRENCY: usize = 4;

/// Builds the router and its webhook worker. Run the worker alongside the router;
/// it drains accepted jobs on shutdown or when the last router is dropped.
pub fn api_router(
    firmware_manager: Arc<FirmwareManager>,
    notifier: Option<Notifier>,
    webhook_secret: Option<String>,
    shutdown: CancellationToken,
) -> (Router, impl Future<Output = ()> + Send + 'static) {
    let (webhook_jobs, mut jobs) = mpsc::channel::<String>(WEBHOOK_QUEUE_CAPACITY);
    let app_state = AppState {
        firmware_manager: Arc::clone(&firmware_manager),
        webhook_jobs,
        webhook_secret: webhook_secret
            .filter(|secret| !secret.is_empty())
            .map(Arc::from),
    };

    let router = Router::new()
        .route("/version", get(version_handler))
        .route("/firmware", get(firmware_handler))
        .route("/health", get(health_handler))
        .route("/webhooks/harbor", post(harbor_webhook_handler))
        .layer(middleware::from_fn(track_metrics))
        .with_state(app_state)
        .layer(TraceLayer::new_for_http());

    let worker = async move {
        // Different devices run concurrently (bounded); a device never has two pushes
        // in progress, so an older download cannot publish after a newer one. Pushes that
        // arrive while a device is busy collapse into one follow-up refresh, which reads
        // the registry's latest state anyway.
        let mut tasks = JoinSet::new();
        let mut running = HashMap::new();
        let mut pending = HashSet::new();
        let mut accepting = true;

        let spawn = |tasks: &mut JoinSet<()>, device_id: String| {
            let manager = Arc::clone(&firmware_manager);
            let notifier = notifier.clone();
            let task_device = device_id.clone();
            let handle = tasks.spawn(
                async move {
                    process_push(&manager, notifier.as_ref(), task_device).await;
                }
                .in_current_span(),
            );
            (handle.id(), device_id)
        };

        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled(), if !jobs.is_closed() => jobs.close(),
                Some(done) = tasks.join_next_with_id() => {
                    let id = match done {
                        Ok((id, ())) => id,
                        Err(join_error) => {
                            error!(error = %join_error, "Webhook job failed");
                            join_error.id()
                        }
                    };
                    if let Some(device_id) = running.remove(&id) {
                        if pending.remove(&device_id) {
                            let (id, device_id) = spawn(&mut tasks, device_id);
                            running.insert(id, device_id);
                        }
                    }
                },
                // Leave excess jobs in the bounded channel, not in spawned tasks.
                job = jobs.recv(), if accepting && running.len() < WEBHOOK_CONCURRENCY => match job {
                    Some(device_id) if running.values().any(|d| d == &device_id) => {
                        pending.insert(device_id);
                    }
                    Some(device_id) => {
                        let (id, device_id) = spawn(&mut tasks, device_id);
                        running.insert(id, device_id);
                    }
                    None => accepting = false,
                },
                else => break,
            }
        }
    };
    (router, worker)
}
