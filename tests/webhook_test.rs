//! Harbor webhook integration tests.

mod common;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use rumqttc::{AsyncClient, MqttOptions, QoS};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::mosquitto::Mosquitto;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

use common::{
    create_app, create_app_with_mqtt, create_app_with_webhook_secret, init_tracing,
    MockRegistryBuilder, TestFirmware,
};

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_harbor_webhook_triggers_mqtt_notification() {
    init_tracing();

    // Setup mock registry with firmware
    // Note: device_id must match what webhook handler extracts from repository.name
    let firmware = TestFirmware::new("device-123", "1.0.0", b"webhook test firmware");
    let newer = TestFirmware::new("device-123", "2.0.0", b"new firmware");
    let registry = MockRegistryBuilder::new()
        .await
        .with_firmware(firmware.clone())
        .await
        .with_firmware(newer.clone())
        .await
        .build()
        .await;
    let tags_path = "/v2/device-123/tags/list";
    Mock::given(method("GET"))
        .and(path(tags_path))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"name": "device-123", "tags": ["1.0.0"]}))
                .set_delay(Duration::from_millis(500)),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(registry.server())
        .await;

    // Start MQTT broker
    let mosquitto = Mosquitto::default().start().await.expect("start mosquitto");
    let mqtt_port = mosquitto.get_host_port_ipv4(1883).await.expect("get port");

    // Setup MQTT subscriber to verify the notification
    let mut mqttoptions = MqttOptions::new("test-subscriber", "127.0.0.1", mqtt_port);
    mqttoptions.set_keep_alive(Duration::from_secs(5));
    let (client, mut eventloop) = AsyncClient::new(mqttoptions, 10);

    client
        .subscribe("otaflux/device-123", QoS::AtMostOnce)
        .await
        .expect("subscribe");

    // Channel to receive published messages
    let (tx, mut rx) = tokio::sync::mpsc::channel::<rumqttc::Publish>(1);
    tokio::spawn(async move {
        loop {
            match eventloop.poll().await {
                Ok(rumqttc::Event::Incoming(rumqttc::Packet::Publish(p))) => {
                    if tx.send(p).await.is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    eprintln!("MQTT error: {e:?}");
                    break;
                }
            }
        }
    });

    // Wait for subscriber to connect
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Create app with MQTT notifier
    let (app, _handle) = create_app_with_mqtt(registry.firmware_manager(), mqtt_port);

    // Send Harbor webhook
    let webhook_payload = serde_json::json!({
        "type": "PUSH_ARTIFACT",
        "occur_at": 1_234_567_890,
        "operator": "admin",
        "event_data": {
            "resources": [{
                "digest": "sha256:abc123",
                "tag": "1.0.0",
                "resource_url": format!("{}/repo/device-123:1.0.0", registry.host_port())
            }, {
                "digest": "sha256:abc123",
                "tag": "latest",
                "resource_url": format!("{}/repo/device-123:latest", registry.host_port())
            }],
            "repository": {
                "date_created": 1_234_567_890,
                "name": "device-123",
                "namespace": "repo",
                "repo_full_name": "repo/device-123",
                "repo_type": "private"
            }
        }
    });

    let request = Request::builder()
        .uri("/webhooks/harbor")
        .method("POST")
        .header("Content-Type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&webhook_payload).expect("serialize"),
        ))
        .expect("build request");

    let response = app.clone().oneshot(request).await.expect("send request");
    assert_eq!(response.status(), StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(3), async {
        while registry.request_count(tags_path).await == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("first push started its registry refresh");
    let response = app
        .oneshot(push_request("device-123", None))
        .await
        .expect("send second push while the first is refreshing");
    assert_eq!(response.status(), StatusCode::OK);

    // The final notification on the retained topic must be the newer version.
    for fw in [firmware, newer] {
        let packet = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("receive MQTT message in time")
            .expect("message received");
        assert_eq!(packet.topic, "otaflux/device-123");
        let payload: serde_json::Value = serde_json::from_slice(&packet.payload).unwrap();
        assert_eq!(payload["version"], fw.tag);
        assert_eq!(payload["size"], fw.bytes.len());
    }
    assert_eq!(registry.request_count(tags_path).await, 2);
}

#[tokio::test]
async fn test_harbor_webhook_ignores_non_push_events() {
    init_tracing();

    let registry = MockRegistryBuilder::new().await.build().await;
    let app = create_app(registry.firmware_manager());

    // Send DELETE_ARTIFACT event (should be ignored)
    let webhook_payload = serde_json::json!({
        "type": "DELETE_ARTIFACT",
        "occur_at": 1_234_567_890,
        "operator": "admin",
        "event_data": {
            "resources": [{
                "digest": "sha256:deleted",
                "tag": "1.0.0",
                "resource_url": "registry/repo/device:1.0.0"
            }],
            "repository": {
                "date_created": 1_234_567_890,
                "name": "device",
                "namespace": "repo",
                "repo_full_name": "repo/device",
                "repo_type": "private"
            }
        }
    });

    let request = Request::builder()
        .uri("/webhooks/harbor")
        .method("POST")
        .header("Content-Type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&webhook_payload).expect("serialize"),
        ))
        .expect("build request");

    let response = app.oneshot(request).await.expect("send request");

    // Should still return OK (webhook received) but not process it
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_harbor_webhook_without_notifier() {
    init_tracing();

    // Note: device_id must match what webhook handler extracts from repository.name
    let firmware = TestFirmware::new("device-no-mqtt", "1.0.0", b"no mqtt firmware");
    let registry = MockRegistryBuilder::new()
        .await
        .with_firmware(firmware)
        .await
        .build()
        .await;

    // Create app WITHOUT notifier
    let app = create_app(registry.firmware_manager());

    let webhook_payload = serde_json::json!({
        "type": "PUSH_ARTIFACT",
        "occur_at": 1_234_567_890,
        "operator": "admin",
        "event_data": {
            "resources": [{
                "digest": "sha256:abc123",
                "tag": "1.0.0",
                "resource_url": "registry/repo/device-no-mqtt:1.0.0"
            }],
            "repository": {
                "date_created": 1_234_567_890,
                "name": "device-no-mqtt",
                "namespace": "repo",
                "repo_full_name": "repo/device-no-mqtt",
                "repo_type": "private"
            }
        }
    });

    let request = Request::builder()
        .uri("/webhooks/harbor")
        .method("POST")
        .header("Content-Type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&webhook_payload).expect("serialize"),
        ))
        .expect("build request");

    let response = app.oneshot(request).await.expect("send request");

    // Should return OK even without notifier (graceful degradation)
    assert_eq!(response.status(), StatusCode::OK);
}

fn push_request(device: &str, authorization: Option<&str>) -> Request<Body> {
    let payload = serde_json::json!({
        "type": "PUSH_ARTIFACT",
        "occur_at": 1_234_567_890,
        "operator": "admin",
        "event_data": {
            "resources": [{
                "digest": "sha256:abc123",
                "tag": "1.0.0",
                "resource_url": format!("registry/repo/{device}:1.0.0")
            }],
            "repository": {
                "date_created": 1_234_567_890,
                "name": device,
                "namespace": "repo",
                "repo_full_name": format!("repo/{device}"),
                "repo_type": "private"
            }
        }
    });
    let mut builder = Request::builder()
        .uri("/webhooks/harbor")
        .method("POST")
        .header("Content-Type", "application/json");
    if let Some(value) = authorization {
        builder = builder.header("Authorization", value);
    }
    builder
        .body(Body::from(serde_json::to_vec(&payload).expect("serialize")))
        .expect("build request")
}

#[tokio::test]
async fn webhook_queue_rejects_overflow_and_drains_after_shutdown_signal() {
    let registry = MockRegistryBuilder::new()
        .await
        .with_firmware(TestFirmware::new("device-queue", "1.0.0", b"firmware"))
        .await
        .build()
        .await;
    let shutdown = CancellationToken::new();
    let (router, worker) =
        otaflux::api::router::api_router(registry.firmware_manager(), None, None, shutdown.clone());

    // Leave the worker unpolled until the queue fills.
    for _ in 0..16 {
        let response = router
            .clone()
            .oneshot(push_request("device-queue", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let response = router
        .clone()
        .oneshot(push_request("device-queue", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("drain accepted jobs even while the router still exists");
    let response = router
        .oneshot(push_request("device-queue", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    // Pushes queued while the device is busy collapse into one follow-up refresh.
    assert_eq!(
        registry.request_count("/v2/device-queue/tags/list").await,
        2
    );
}

#[tokio::test]
async fn webhook_queue_stays_bounded_while_worker_is_busy() {
    let registry = MockRegistryBuilder::new().await.build().await;
    let app = create_app(registry.firmware_manager());
    let mut running_paths = Vec::new();
    for i in 0..4 {
        let device = format!("busy-{i}");
        let tags = format!("/v2/{device}/tags/list");
        Mock::given(method("GET"))
            .and(path(&tags))
            .respond_with(ResponseTemplate::new(404).set_delay(Duration::from_secs(10)))
            .with_priority(1)
            .mount(registry.server())
            .await;
        running_paths.push(tags);
        let response = app
            .clone()
            .oneshot(push_request(&device, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    for tags in running_paths {
        tokio::time::timeout(Duration::from_secs(3), async {
            while registry.request_count(&tags).await == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("all four worker slots are busy");
    }

    for i in 0..=16 {
        let device = format!("queued-{i}");
        let response = app
            .clone()
            .oneshot(push_request(&device, None))
            .await
            .unwrap();
        let expected = if i == 16 {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::OK
        };
        assert_eq!(response.status(), expected);
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn test_harbor_webhook_secret_is_enforced() {
    init_tracing();

    let registry = MockRegistryBuilder::new()
        .await
        .with_firmware(TestFirmware::new("device-auth", "1.0.0", b"auth firmware"))
        .await
        .build()
        .await;
    let app = create_app_with_webhook_secret(registry.firmware_manager(), "Bearer s3cret");

    for authorization in [None, Some("Bearer wrong"), Some("Bearer s3cret-but-longer")] {
        let response = app
            .clone()
            .oneshot(push_request("device-auth", authorization))
            .await
            .expect("send request");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{authorization:?}"
        );
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(registry.request_count("/v2/device-auth/tags/list").await, 0);

    let response = app
        .oneshot(push_request("device-auth", Some("Bearer s3cret")))
        .await
        .expect("send request");
    assert_eq!(response.status(), StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(3), async {
        while registry.request_count("/v2/device-auth/tags/list").await == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("authorized webhook triggers a refresh");
}

#[tokio::test]
async fn slow_device_does_not_block_other_devices() {
    init_tracing();

    let slow_blob_fetches = Arc::new(AtomicUsize::new(0));
    let fast = TestFirmware::new("device-fast", "1.0.0", b"fast firmware");
    let registry = MockRegistryBuilder::new()
        .await
        .with_firmware_delayed(
            TestFirmware::new("device-slow", "1.0.0", b"slow firmware"),
            Duration::from_secs(3),
            Arc::clone(&slow_blob_fetches),
        )
        .await
        .with_firmware(fast.clone())
        .await
        .build()
        .await;
    let app = create_app(registry.firmware_manager());

    for device in ["device-slow", "device-fast"] {
        let response = app
            .clone()
            .oneshot(push_request(device, None))
            .await
            .expect("send request");
        assert_eq!(response.status(), StatusCode::OK);
    }

    let fast_blob = format!("/v2/device-fast/blobs/{}", fast.digest);
    tokio::time::timeout(Duration::from_secs(2), async {
        while registry.request_count(&fast_blob).await == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fast device is refreshed while the slow download is still running");
    assert_eq!(slow_blob_fetches.load(Ordering::SeqCst), 1);
}
