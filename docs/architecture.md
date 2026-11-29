# Architecture

## System Overview

```mermaid
flowchart TB
    subgraph External
        Device[IoT Device]
        Registry[OCI Registry]
        MQTT[MQTT Broker]
        Harbor[Harbor Webhook]
    end

    subgraph OtaFlux
        subgraph "Main Server :8080"
            Router[Axum Router]
            Endpoints[API Endpoints]
            WebhookHandler[Webhook Handler]
        end

        subgraph "Metrics Server :9090"
            MetricsRouter[Metrics Router]
            Prometheus[Prometheus Exporter]
        end

        subgraph Core
            FirmwareManager[Firmware Manager]
            Cache[(LRU Cache)]
            RegistryClient[Registry Client]
            Notifier[MQTT Notifier]
        end
    end

    Device -->|HTTP| Router
    Router --> Endpoints
    Router --> WebhookHandler
    
    Harbor -->|POST /webhooks/harbor| WebhookHandler
    
    Endpoints --> FirmwareManager
    WebhookHandler --> FirmwareManager
    WebhookHandler --> Notifier
    
    FirmwareManager --> Cache
    FirmwareManager --> RegistryClient
    RegistryClient --> Registry
    
    Notifier --> MQTT
    
    MetricsRouter --> Prometheus
```

## Caching

OtaFlux uses an LRU (Least Recently Used) cache to store firmware binaries in memory.

- **Default size**: 100 entries (configurable via `--cache-size`)
- **Eviction policy**: When the cache is full, the least recently accessed entry is evicted
- **Cache key**: Device ID (repository name)
- **Cache value**: Firmware binary, version, CRC32, and size

OtaFlux resolves the current registry manifest on each refresh. It downloads the
binary only if the cache does not contain the selected version and manifest digest.

### Cache Invalidation

The cache validates entries using both version and manifest digest:

- **Version check**: Compares semver tags to detect new releases
- **Digest check**: Compares manifest digests to detect rebuilt artifacts with the same version tag

This ensures devices receive the latest binary even when the version number doesn't change.

## Concurrency

- **Thread-safe cache**: Protected by `parking_lot::Mutex` for fast, non-poisoning locks
- **Async I/O**: All registry and MQTT operations use Tokio async runtime
- **Graceful shutdown**: Ctrl+C or SIGTERM triggers coordinated shutdown of all servers. HTTP requests and accepted webhook jobs share a 20s deadline, then MQTT gets up to 2s to flush
- **Shared refreshes**: Concurrent requests for the same device share one registry refresh and its result, even if the first request disconnects. Push webhooks always start a new refresh, and later requests join it
