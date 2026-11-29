# Harbor Webhook Integration

OtaFlux receives webhooks from Harbor to trigger immediate firmware fetching and
MQTT notifications when new images are pushed. This eliminates polling and
enables real-time update notifications.

## Overview

```mermaid
sequenceDiagram
    participant CI as CI/CD Pipeline
    participant Harbor as Harbor Registry
    participant OtaFlux as OtaFlux
    participant MQTT as MQTT Broker
    participant Device as IoT Device

    CI->>Harbor: Push firmware image
    Harbor->>OtaFlux: POST /webhooks/harbor
    OtaFlux->>Harbor: Fetch image metadata
    Harbor-->>OtaFlux: Manifest + binary
    OtaFlux->>OtaFlux: Verify signature (if configured)
    OtaFlux->>OtaFlux: Compute CRC32, cache firmware
    OtaFlux->>MQTT: Publish notification
    MQTT->>Device: Deliver notification
    Device->>OtaFlux: GET /firmware?device=...
    OtaFlux-->>Device: Firmware binary (from cache)

    Note over MQTT,Device: Async notification
```

## Harbor Setup

### Step 1: Navigate to Webhooks

1. Log in to Harbor
2. Go to your project (e.g., `my-project`)
3. Click **Webhooks** tab
4. Click **+ New Webhook**

### Step 2: Configure the Webhook

| Field | Value |
|-------|-------|
| **Name** | OtaFlux Notifications |
| **Description** | Trigger OtaFlux on firmware push |
| **Notify Type** | HTTP |
| **Event Type** | Artifact pushed |
| **Endpoint URL** | `http://otaflux:8080/webhooks/harbor` |
| **Auth Header** | Value of `WEBHOOK_SECRET` (see Security section) |
| **Verify Remote Certificate** | Enable if using HTTPS |

### Step 3: Test the Webhook

1. Click **Test Endpoint** to verify connectivity
2. Push a test image to trigger a real webhook
3. Check OtaFlux logs for confirmation

## Webhook Payload

OtaFlux expects the standard Harbor webhook format for `PUSH_ARTIFACT` events:

```json
{
  "type": "PUSH_ARTIFACT",
  "occur_at": 1704067200,
  "operator": "admin",
  "event_data": {
    "resources": [
      {
        "digest": "sha256:abc123def456...",
        "tag": "1.0.0",
        "resource_url": "registry.example.com/my-project/esp32-sensor:1.0.0"
      }
    ],
    "repository": {
      "date_created": 1704067000,
      "name": "esp32-sensor",
      "namespace": "my-project",
      "repo_full_name": "my-project/esp32-sensor",
      "repo_type": "private"
    }
  }
}
```

### Payload Fields

| Field | Description |
|-------|-------------|
| `type` | Event type (only `PUSH_ARTIFACT` is processed) |
| `occur_at` | Unix timestamp of the event |
| `operator` | User who triggered the push |
| `event_data.resources[].tag` | Pushed image tag; OtaFlux selects the latest version from the registry instead |
| `event_data.resources[].digest` | Pushed image digest; OtaFlux verifies the selected registry manifest, not the webhook digest |
| `event_data.repository.name` | Device/repository name |
| `event_data.repository.namespace` | Project namespace |

## Supported Events

| Event Type | Action |
|------------|--------|
| `PUSH_ARTIFACT` | Fetch firmware, update cache, publish MQTT notification |
| Other events | Logged and ignored |

## Workflow Details

When OtaFlux receives a `PUSH_ARTIFACT` webhook:

1. **Authenticate** - If `WEBHOOK_SECRET` is set, reject requests whose
   `Authorization` header does not match with `401 Unauthorized`
2. **Parse payload** - Extract the repository name and ignore events with no resources
3. **Queue the push** - Return `200 OK` once queued. Return `503 Service Unavailable`
   if the queue is full so Harbor can retry. Up to 4 devices are processed concurrently,
   one push at a time per device. Pushes received while a device is busy collapse into a
   single follow-up refresh when the worker can read them from the queue. On shutdown
   (Ctrl+C or SIGTERM), new pushes are rejected and accepted jobs share a 20s deadline
   with active HTTP requests.
4. **Fetch firmware** - Start a new registry refresh. It does not reuse a refresh
   that was already running, which may have listed tags before the push
5. **Verify signature** - If Cosign is configured, verify the signature
6. **Cache firmware** - Store binary with CRC32 and metadata
7. **Publish notification** - Send MQTT message (if configured)

## Security

### Harbor Authentication Headers

Set `--webhook-secret` / `WEBHOOK_SECRET` (Helm: `otaflux.webhookSecret`) and put
the same value in the webhook's **Auth Header** field in Harbor. Harbor sends it as
the `Authorization` header, and OtaFlux rejects requests where it does not match
exactly. Without a secret, anyone who can reach the endpoint can trigger registry
refreshes and MQTT notifications, and OtaFlux logs a warning at startup.

### TLS/HTTPS

Always use HTTPS in production:

1. Terminate TLS at your ingress/load balancer
2. Enable "Verify Remote Certificate" in Harbor webhook settings
3. Use valid certificates (not self-signed) for easier configuration

## Error Handling

### Webhook Response Codes

| Code | Meaning | Harbor Behavior |
|------|---------|-----------------|
| `200 OK` | Success | Mark delivery successful |
| `4xx` | Client error | Mark delivery failed, no retry |
| `5xx` | Server error | Retry with exponential backoff |

### OtaFlux Error Scenarios

| Scenario | Log Message | Response |
|----------|-------------|----------|
| Successful processing | `Queued firmware notification` | 200 OK |
| Missing or invalid `Authorization` | `Rejected Harbor webhook ...` | 401 Unauthorized |
| Firmware fetch failed | `Failed to get firmware` | 200 OK (logged after the response) |
| MQTT not configured | — | 200 OK |
| Webhook queue unavailable | `Harbor webhook queue is unavailable` | 503 Service Unavailable |
| Invalid payload | `Failed to parse webhook` | 400 Bad Request |

> **Note**: OtaFlux returns 200 OK even for some errors to prevent Harbor from
> retrying. Check logs for detailed error information.

## Testing

Run the **Harbor E2E** workflow manually in GitHub Actions, or run locally:

```bash
bash tests/harbor/run.sh
```

The runner needs Docker with Compose 2.24.4 or newer and `jq`. It uses a pinned
ORAS image, so no local ORAS install is needed. Harbor uses Linux amd64 images
and reserves local port `1514` for its logger, so stop any other Harbor instance
first. The test pushes to a private Harbor project,
checks the MQTT notification before any firmware request, and compares the
firmware download with the original bytes. It tears down the temporary stack
on exit. This test is separate from `cargo test`.

For a quick check without Harbor, send a test webhook using curl:

```bash
curl -X POST http://localhost:8080/webhooks/harbor \
  -H "Content-Type: application/json" \
  -H "Authorization: $WEBHOOK_SECRET" \
  -d '{
    "type": "PUSH_ARTIFACT",
    "occur_at": 1704067200,
    "operator": "admin",
    "event_data": {
      "resources": [{
        "digest": "sha256:abc123",
        "tag": "1.0.0",
        "resource_url": "registry/project/device:1.0.0"
      }],
      "repository": {
        "date_created": 1704067000,
        "name": "esp32-sensor",
        "namespace": "my-project",
        "repo_full_name": "my-project/esp32-sensor",
        "repo_type": "private"
      }
    }
  }'
```
