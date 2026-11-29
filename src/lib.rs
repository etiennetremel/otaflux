pub mod api;
pub mod firmware_manager;
pub mod metrics;
pub mod notifier;
pub mod registry;

use anyhow::Result;
use clap::Parser;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use tracing_subscriber::{filter::LevelFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use crate::api::router::api_router;
use crate::firmware_manager::FirmwareManager;
use crate::metrics::router::metrics_router;
use crate::notifier::{Notifier, TlsConfig};

const DEFAULT_CACHE_SIZE: usize = 100;
/// Initial backoff delay for MQTT reconnection attempts (in milliseconds).
const MQTT_INITIAL_BACKOFF_MS: u64 = 100;
/// Maximum backoff delay for MQTT reconnection attempts (in milliseconds).
/// Caps the exponential growth to prevent excessively long waits.
const MQTT_MAX_BACKOFF_MS: u64 = 30_000;
/// Maximum time to drain HTTP requests and accepted webhooks after a shutdown signal.
/// With the 2s MQTT flush this stays below Kubernetes' default 30s termination grace period.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None)]
pub struct Cli {
    #[clap(long, env)]
    pub registry_url: String,
    #[clap(long, env)]
    pub mqtt_url: Option<String>,
    #[clap(long, env, default_value = "")]
    pub mqtt_username: String,
    #[clap(long, env, default_value = "")]
    pub mqtt_password: String,
    #[clap(long, env, default_value = "")]
    pub mqtt_topic: String,
    /// Path to MQTT CA certificate file (enables TLS if provided)
    #[clap(long, env)]
    pub mqtt_ca_cert_path: Option<String>,
    /// Path to MQTT client certificate file
    #[clap(long, env)]
    pub mqtt_client_cert_path: Option<String>,
    /// Path to MQTT client key file
    #[clap(long, env)]
    pub mqtt_client_key_path: Option<String>,
    #[clap(long, env)]
    pub repository_prefix: String,
    #[clap(long, env)]
    pub registry_username: String,
    #[clap(long, env)]
    pub registry_password: String,
    #[clap(long, env, required(false), default_value_t = false)]
    pub registry_insecure: bool,
    #[clap(long, env, required(false))]
    pub cosign_pub_key_path: Option<String>,
    #[clap(long, env, default_value = "0.0.0.0:8080")]
    pub listen_addr: String,
    #[clap(long, env, default_value = "0.0.0.0:9090")]
    pub metrics_listen_addr: String,
    #[clap(long, env, default_value = "info")]
    log_level: LevelFilter,
    #[clap(long, env, default_value_t = DEFAULT_CACHE_SIZE)]
    pub cache_size: usize,
    /// Value webhook senders must send in the `Authorization` header (e.g. Harbor's
    /// "Auth Header"). Webhooks are unauthenticated when unset.
    #[clap(long, env, hide_env_values = true)]
    pub webhook_secret: Option<String>,
}

/// Runs the `OtaFlux` server with the provided CLI configuration.
///
/// This function initializes logging, sets up graceful shutdown handling,
/// creates the firmware manager, and starts both the main API server and
/// metrics server. It also optionally initializes an MQTT notifier if
/// configured.
///
/// # Arguments
///
/// * `cli` - The parsed command-line arguments containing server configuration.
///
/// # Errors
///
/// Returns an error if:
/// - The firmware manager fails to initialize.
/// - Reading MQTT TLS certificates fails.
/// - The MQTT notifier fails to initialize.
/// - Binding to the configured listen addresses fails.
///
/// # Panics
///
/// Panics if the Ctrl+C or SIGTERM signal handler fails to register.
#[allow(clippy::too_many_lines)]
pub async fn run(cli: Cli) -> Result<()> {
    // Initialize logging
    tracing_subscriber::registry()
        .with(cli.log_level)
        .with(fmt::layer())
        .init();

    // Graceful shutdown setup
    let cancel_token = CancellationToken::new();

    let ctrl_c_listener_task = tokio::spawn({
        let cancel_token_clone = cancel_token.clone();
        async move {
            let signal = shutdown_signal().await;
            info!("{signal} received, proceeding with graceful shutdown...");
            cancel_token_clone.cancel();
        }
    });

    // Firmware manager initialization
    let firmware_manager = Arc::new(FirmwareManager::with_cache_size(
        cli.registry_url,
        cli.registry_username,
        cli.registry_password,
        cli.registry_insecure,
        &cli.repository_prefix,
        cli.cosign_pub_key_path,
        cli.cache_size,
    )?);

    info!(
        cache_size = cli.cache_size,
        "Firmware manager created. Server will fetch firmware on demand per device."
    );

    let fm = Arc::clone(&firmware_manager);

    if cli.webhook_secret.as_deref().is_none_or(str::is_empty) {
        warn!("WEBHOOK_SECRET is not set: /webhooks/harbor accepts unauthenticated requests");
    }

    let main_server_cancel_token = cancel_token.clone();
    let metrics_server_cancel_token = cancel_token.clone();

    // MQTT notifier setup
    let mut notifier: Option<Notifier> = None;
    let mut mqtt_task = None;
    let mqtt_cancel_token = CancellationToken::new();
    if let Some(mqtt_url) = cli.mqtt_url {
        // Build TLS config if CA certificate path is provided
        let tls_config = if let Some(ca_path) = &cli.mqtt_ca_cert_path {
            let ca_cert = std::fs::read(ca_path)
                .map_err(|e| anyhow::anyhow!("Failed to read MQTT CA cert: {e}"))?;

            // Client auth is optional - only if both cert and key are provided
            let client_auth = match (&cli.mqtt_client_cert_path, &cli.mqtt_client_key_path) {
                (Some(cert_path), Some(key_path)) => {
                    let client_cert = std::fs::read(cert_path)
                        .map_err(|e| anyhow::anyhow!("Failed to read MQTT client cert: {e}"))?;
                    let client_key = std::fs::read(key_path)
                        .map_err(|e| anyhow::anyhow!("Failed to read MQTT client key: {e}"))?;
                    Some((client_cert, client_key))
                }
                (None, None) => None,
                _ => {
                    warn!(
                        "Incomplete MQTT client auth configuration: both mqtt_client_cert_path and \
                         mqtt_client_key_path must be provided for client authentication. \
                         Continuing without client auth."
                    );
                    None
                }
            };

            Some(TlsConfig {
                ca_cert,
                client_auth,
            })
        } else {
            None
        };

        match Notifier::new(
            mqtt_url,
            cli.mqtt_username,
            cli.mqtt_password,
            cli.mqtt_topic,
            tls_config,
        ) {
            Ok((n, mut eventloop)) => {
                notifier = Some(n);
                let mqtt_cancel_token = mqtt_cancel_token.clone();
                mqtt_task = Some(tokio::spawn(async move {
                    use rumqttc::{Event, Outgoing, Packet};
                    let mut consecutive_errors: u32 = 0;
                    loop {
                        tokio::select! {
                            () = mqtt_cancel_token.cancelled() => {
                                info!("MQTT event loop shutting down");
                                break;
                            }
                            result = eventloop.poll() => {
                                match result {
                                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                                        if consecutive_errors > 0 {
                                            info!(
                                                previous_errors = consecutive_errors,
                                                "MQTT connection restored"
                                            );
                                        }
                                        consecutive_errors = 0;
                                    }
                                    Ok(Event::Outgoing(Outgoing::Disconnect)) => break,
                                    Ok(_) => {}
                                    Err(e) => {
                                        consecutive_errors = consecutive_errors.saturating_add(1);

                                        if consecutive_errors == 1 {
                                            error!(error = ?e, "MQTT connection error");
                                        } else {
                                            debug!(
                                                error = ?e,
                                                consecutive_errors,
                                                "MQTT still disconnected"
                                            );
                                        }

                                        let backoff_ms = MQTT_INITIAL_BACKOFF_MS
                                            .saturating_mul(2_u64.saturating_pow(consecutive_errors.saturating_sub(1)))
                                            .min(MQTT_MAX_BACKOFF_MS);

                                        // Use select to allow cancellation during backoff sleep
                                        tokio::select! {
                                            () = mqtt_cancel_token.cancelled() => {
                                                info!("MQTT event loop shutting down during backoff");
                                                break;
                                            }
                                            () = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                                        }
                                    }
                                }
                            }
                        }
                    }
                }));
            }
            Err(e) => {
                error!("Failed to initialize notifier: {:?}", e);
                return Err(e);
            }
        }
    }

    let mqtt_shutdown = notifier.clone();
    let servers = tokio::select! {
        result = async {
            tokio::try_join!(
                start_main_server(
                    &cli.listen_addr,
                    Arc::clone(&fm),
                    notifier,
                    cli.webhook_secret,
                    main_server_cancel_token,
                ),
                start_metrics_server(&cli.metrics_listen_addr, metrics_server_cancel_token),
            )
        } => result.map(|_| true),
        () = async {
            cancel_token.cancelled().await;
            tokio::time::sleep(SHUTDOWN_DRAIN_TIMEOUT).await;
        } => {
            warn!(
                timeout_secs = SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
                "Shutdown drain timed out; remaining HTTP requests and webhook jobs dropped"
            );
            Ok(false)
        }
    };
    // Keep MQTT polling while the worker drains. MQTT sends queued publishes
    // before this disconnect request; don't wait indefinitely for a failed broker.
    if let (Some(notifier), Some(mut task)) = (mqtt_shutdown, mqtt_task) {
        if servers.is_ok() {
            let flushed = tokio::time::timeout(Duration::from_secs(2), async {
                notifier.disconnect().await.is_ok() && (&mut task).await.is_ok()
            })
            .await;
            if !matches!(flushed, Ok(true)) {
                warn!("MQTT did not finish draining before shutdown");
            }
        }
        mqtt_cancel_token.cancel();
        if !task.is_finished() {
            let _ = task.await;
        }
    }
    let drained = servers?;

    // Waits for signal before exiting gracefully
    ctrl_c_listener_task.await?;

    if drained {
        info!("All services shut down gracefully.");
    } else {
        info!("Shutdown complete; drain deadline exceeded.");
    }

    Ok(())
}

/// Waits for Ctrl+C (SIGINT) or, on Unix, SIGTERM (sent by Kubernetes and `podman stop`).
async fn shutdown_signal() -> &'static str {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to listen for Ctrl+C signal");
    };
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("Failed to listen for SIGTERM");
        tokio::select! {
            () = ctrl_c => "Ctrl+C",
            _ = terminate.recv() => "SIGTERM",
        }
    }
    #[cfg(not(unix))]
    {
        ctrl_c.await;
        "Ctrl+C"
    }
}

async fn start_main_server(
    listen_address: &str,
    firmware_manager: Arc<FirmwareManager>,
    notifier: Option<Notifier>,
    webhook_secret: Option<String>,
    cancel_token: CancellationToken,
) -> Result<()> {
    let listener = TcpListener::bind(listen_address).await?;
    info!("OtaFlux listening on {}", listener.local_addr()?);

    let (router, worker) = api_router(
        firmware_manager,
        notifier,
        webhook_secret,
        cancel_token.clone(),
    );
    let (server, ()) = tokio::join!(
        async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(cancel_token.cancelled_owned())
                .await
        },
        worker,
    );
    server?;
    info!("Main server shut down gracefully");
    Ok(())
}

async fn start_metrics_server(listen_address: &str, cancel_token: CancellationToken) -> Result<()> {
    let listener = TcpListener::bind(listen_address).await?;
    info!("Metrics server listening on {}", listener.local_addr()?);

    let shutdown_future = async move {
        cancel_token.cancelled().await;
    };

    axum::serve(listener, metrics_router())
        .with_graceful_shutdown(shutdown_future) // Pass the 'static future
        .await?;
    info!("Metrics server shut down gracefully");
    Ok(())
}
