use anyhow::{anyhow, Result};
use bytes::Bytes;
use lru::LruCache;
use oci_client::errors::{OciDistributionError, OciErrorCode};
use parking_lot::Mutex;
use semver::Version;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::{collections::HashMap, fmt};
use tokio::sync::watch;
use tracing::{instrument, Instrument};

use crate::registry::RegistryClient;

/// Default maximum number of firmware entries to cache.
const DEFAULT_CACHE_SIZE: usize = 100;

#[derive(Clone, Debug)]
pub struct FirmwareInfo {
    pub binary: Bytes,
    pub crc: u32,
    pub version: Version,
    pub size: usize,
    /// The manifest digest from the registry, used to detect rebuilt artifacts
    /// with the same semver tag.
    pub manifest_digest: String,
}

#[derive(Clone, Debug)]
pub enum FirmwareError {
    InvalidDevice,
    NotFound,
    Upstream(Arc<anyhow::Error>),
}

impl fmt::Display for FirmwareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDevice => f.write_str("invalid device identifier"),
            Self::NotFound => f.write_str("no firmware found"),
            Self::Upstream(error) => write!(f, "firmware fetch failed: {error}"),
        }
    }
}

impl std::error::Error for FirmwareError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Upstream(error) => Some(error.as_ref().as_ref()),
            _ => None,
        }
    }
}

impl From<anyhow::Error> for FirmwareError {
    fn from(error: anyhow::Error) -> Self {
        Self::Upstream(Arc::new(error))
    }
}

impl FirmwareError {
    fn discovery(error: anyhow::Error) -> Self {
        match error.downcast_ref::<OciDistributionError>() {
            Some(OciDistributionError::ServerError { code: 404, .. }) => Self::NotFound,
            Some(OciDistributionError::RegistryError { envelope, .. })
                if !envelope.errors.is_empty()
                    && envelope.errors.iter().all(|error| {
                        matches!(
                            error.code,
                            OciErrorCode::NameUnknown
                                | OciErrorCode::ManifestUnknown
                                | OciErrorCode::NotFound
                        )
                    }) =>
            {
                Self::NotFound
            }
            _ => Self::from(error),
        }
    }
}

type FirmwareResult = Result<Arc<FirmwareInfo>, FirmwareError>;

struct InFlight {
    id: u64,
    rx: watch::Receiver<Option<FirmwareResult>>,
}

struct CacheState {
    entries: LruCache<String, Arc<FirmwareInfo>>,
    in_flight: HashMap<String, InFlight>,
    next_fetch_id: u64,
}

#[derive(Clone)]
pub struct FirmwareManager {
    cache: Arc<Mutex<CacheState>>,
    client: Arc<RegistryClient>,
}

fn registry_authority(url: &str, insecure: bool) -> Result<String> {
    let scheme = if insecure { "http" } else { "https" };
    let url = if url.contains("://") {
        reqwest::Url::parse(url)?
    } else {
        reqwest::Url::parse(&format!("{scheme}://{url}"))?
    };
    if url.scheme() != scheme {
        let hint = if insecure {
            "unset --registry-insecure (REGISTRY_INSECURE) to use an https:// registry"
        } else {
            "set --registry-insecure (REGISTRY_INSECURE=true) to use an http:// registry"
        };
        return Err(anyhow!(
            "Registry URL scheme '{}' does not match the configured protocol: {hint}",
            url.scheme()
        ));
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(anyhow!(
            "Registry URL must be a host[:port] or a {scheme} URL without credentials or a path"
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("Registry URL must have a host"))?;
    if let Some(port) = url.port() {
        Ok(format!("{host}:{port}"))
    } else if !host.contains('.') && host != "localhost" {
        // A single-label host without a port would be interpreted as a Docker Hub namespace.
        let port = if insecure { 80 } else { 443 };
        Ok(format!("{host}:{port}"))
    } else {
        Ok(host.to_owned())
    }
}

impl FirmwareManager {
    /// Creates a new instance of `FirmwareManager` with default cache size.
    ///
    /// # Arguments
    ///
    /// * `url` - The base URL of the OCI registry.
    /// * `username` - The username for registry authentication.
    /// * `password` - The password for registry authentication.
    /// * `insecure` - A boolean indicating whether to allow insecure connections to the registry.
    /// * `prefix` - The repository prefix to use within the registry.
    /// * `cosign_pub_key_path` - An optional path to a cosign public key for signature verification.
    ///
    /// # Returns
    ///
    /// A `Result` containing the new `FirmwareManager` instance or an error if initialization fails.
    ///
    /// # Errors
    ///
    /// Returns an error if the `RegistryClient` fails to initialize.
    pub fn new(
        url: impl AsRef<str>,
        username: String,
        password: String,
        insecure: bool,
        prefix: &str,
        cosign_pub_key_path: Option<String>,
    ) -> Result<Self, anyhow::Error> {
        Self::with_cache_size(
            url,
            username,
            password,
            insecure,
            prefix,
            cosign_pub_key_path,
            DEFAULT_CACHE_SIZE,
        )
    }

    /// Creates a new instance of `FirmwareManager` with a custom cache size.
    ///
    /// # Arguments
    ///
    /// * `url` - The base URL of the OCI registry.
    /// * `username` - The username for registry authentication.
    /// * `password` - The password for registry authentication.
    /// * `insecure` - A boolean indicating whether to allow insecure connections to the registry.
    /// * `prefix` - The repository prefix to use within the registry.
    /// * `cosign_pub_key_path` - An optional path to a cosign public key for signature verification.
    /// * `cache_size` - Maximum number of firmware entries to cache.
    ///
    /// # Returns
    ///
    /// A `Result` containing the new `FirmwareManager` instance or an error if initialization fails.
    ///
    /// # Errors
    ///
    /// Returns an error if the `RegistryClient` fails to initialize or `cache_size` is 0.
    pub fn with_cache_size(
        url: impl AsRef<str>,
        username: String,
        password: String,
        insecure: bool,
        prefix: &str,
        cosign_pub_key_path: Option<String>,
        cache_size: usize,
    ) -> Result<Self, anyhow::Error> {
        let authority = registry_authority(url.as_ref(), insecure)?;
        let prefix = prefix.trim_end_matches('/');
        let repository = if prefix.is_empty() {
            authority
        } else {
            format!("{authority}/{prefix}")
        };
        let registry_client = RegistryClient::new(
            repository,
            username,
            password,
            insecure,
            cosign_pub_key_path,
        )?;

        let cache_capacity = NonZeroUsize::new(cache_size)
            .ok_or_else(|| anyhow!("Cache size must be greater than 0"))?;

        Ok(Self {
            cache: Arc::new(Mutex::new(CacheState {
                entries: LruCache::new(cache_capacity),
                in_flight: HashMap::new(),
                next_fetch_id: 0,
            })),
            client: Arc::new(registry_client),
        })
    }

    /// Retrieves firmware, sharing the result of a concurrent fetch for the same device.
    ///
    /// # Errors
    /// Returns an error for invalid device IDs, missing firmware, or failed registry access
    /// or verification.
    #[instrument(skip(self))]
    pub async fn get_firmware(&self, device_id: &str) -> FirmwareResult {
        self.load(device_id, false).await
    }

    /// Retrieves firmware from a registry refresh that starts after this call.
    ///
    /// Use this when the registry is known to have changed (e.g. on a push webhook): a
    /// fetch already in flight may have listed tags before the push and would return a
    /// stale version. Later callers of [`Self::get_firmware`] join this newer refresh.
    ///
    /// # Errors
    /// Same as [`Self::get_firmware`].
    #[instrument(skip(self))]
    pub async fn refresh_firmware(&self, device_id: &str) -> FirmwareResult {
        self.load(device_id, true).await
    }

    async fn load(&self, device_id: &str, force_new: bool) -> FirmwareResult {
        let mut rx = {
            let mut cache = self.cache.lock();
            let joinable = if force_new {
                None
            } else {
                cache
                    .in_flight
                    .get(device_id)
                    .filter(|in_flight| in_flight.rx.has_changed().is_ok())
                    .map(|in_flight| in_flight.rx.clone())
            };
            if let Some(rx) = joinable {
                rx
            } else {
                let id = cache.next_fetch_id;
                cache.next_fetch_id = cache.next_fetch_id.wrapping_add(1);
                let (tx, rx) = watch::channel(None);
                cache
                    .in_flight
                    .insert(device_id.to_owned(), InFlight { id, rx: rx.clone() });
                let manager = self.clone();
                let device_id = device_id.to_owned();
                // The shared fetch outlives any individual HTTP request.
                tokio::spawn(
                    async move {
                        let result = manager.fetch_firmware(&device_id).await;
                        let mut cache = manager.cache.lock();
                        // A superseded fetch can answer its own waiters but must not
                        // overwrite a cache entry from a newer refresh.
                        if cache
                            .in_flight
                            .get(&device_id)
                            .is_some_and(|in_flight| in_flight.id == id)
                        {
                            cache.in_flight.remove(&device_id);
                            if let Ok(info) = &result {
                                cache.entries.put(device_id, Arc::clone(info));
                                #[allow(clippy::cast_precision_loss)]
                                metrics::gauge!("firmware_cache_entries")
                                    .set(cache.entries.len() as f64);
                            }
                        }
                        tx.send_replace(Some(result));
                    }
                    .in_current_span(),
                );
                rx
            }
        };

        rx.wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|result| result.clone())
            .unwrap_or_else(|| Err(anyhow!("Firmware fetch ended without a result").into()))
    }

    async fn fetch_firmware(&self, device_id: &str) -> FirmwareResult {
        let repository = self
            .client
            .image_path(device_id, "latest")
            .map_err(|_| FirmwareError::InvalidDevice)?;
        let (tag, version) = self
            .client
            .fetch_tags(&repository)
            .await
            .map_err(FirmwareError::discovery)?
            .into_iter()
            .filter_map(|tag| {
                Version::parse(tag.strip_prefix('v').unwrap_or(&tag))
                    .ok()
                    .map(|version| (tag, version))
            })
            // `1.0.0` and `v1.0.0` are equal versions; prefer the unprefixed tag so the
            // choice does not depend on the registry's tag order.
            .max_by(|(tag_a, a), (tag_b, b)| {
                a.cmp(b)
                    .then_with(|| tag_b.starts_with('v').cmp(&tag_a.starts_with('v')))
            })
            .ok_or(FirmwareError::NotFound)?;
        let image_ref = self.client.image_path(device_id, &tag)?;
        let (manifest, manifest_digest) = self
            .client
            .fetch_manifest(&image_ref)
            .await
            .map_err(FirmwareError::discovery)?;

        if let Some(info) = self
            .cache
            .lock()
            .entries
            .get(device_id)
            .filter(|info| info.version == version && info.manifest_digest == manifest_digest)
        {
            metrics::counter!("firmware_cache_hit_total", "device_id" => device_id.to_owned())
                .increment(1);
            return Ok(Arc::clone(info));
        }

        metrics::counter!("firmware_cache_miss_total", "device_id" => device_id.to_owned())
            .increment(1);
        let binary = Bytes::from(
            self.client
                .fetch_blob(&image_ref, manifest, &manifest_digest)
                .await?,
        );
        Ok(Arc::new(FirmwareInfo {
            version,
            size: binary.len(),
            crc: crc32fast::hash(&binary),
            binary,
            manifest_digest,
        }))
    }
}
