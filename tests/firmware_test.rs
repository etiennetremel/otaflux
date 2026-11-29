//! Firmware endpoint integration tests.

mod common;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use otaflux::firmware_manager::FirmwareManager;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::{body_to_bytes, create_app, init_tracing, MockRegistryBuilder, TestFirmware};

#[tokio::test]
async fn test_firmware_endpoint_returns_binary() {
    init_tracing();

    let firmware_content = b"actual firmware binary data here";
    let firmware = TestFirmware::new("device-002", "2.0.0", firmware_content);
    let registry = MockRegistryBuilder::new()
        .await
        .with_firmware(firmware)
        .await
        .build()
        .await;

    let app = create_app(registry.firmware_manager());

    let request = Request::builder()
        .uri("/firmware?device=device-002")
        .method("GET")
        .body(Body::empty())
        .expect("build request");

    let response = app.oneshot(request).await.expect("send request");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .map(|v| v.to_str().unwrap_or("")),
        Some("application/octet-stream"),
        "Content-Type should be octet-stream"
    );

    let body = body_to_bytes(response.into_body()).await;
    assert_eq!(body, firmware_content, "Firmware binary should match");
}

#[tokio::test]
async fn test_firmware_endpoint_device_not_found() {
    init_tracing();

    let registry = MockRegistryBuilder::new().await.build().await;
    let app = create_app(registry.firmware_manager());

    let request = Request::builder()
        .uri("/firmware?device=nonexistent-device")
        .method("GET")
        .body(Body::empty())
        .expect("build request");

    let response = app.oneshot(request).await.expect("send request");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_firmware_cache_hit() {
    init_tracing();

    let firmware = TestFirmware::new("device-cache", "1.0.0", b"cached firmware");
    let registry = MockRegistryBuilder::new()
        .await
        .with_firmware(firmware.clone())
        .await
        .build()
        .await;

    // Use the same firmware manager for both requests to test caching
    let fm = registry.firmware_manager();

    // First request - should fetch from registry
    let app1 = create_app(Arc::clone(&fm));
    let request1 = Request::builder()
        .uri("/firmware?device=device-cache")
        .method("GET")
        .body(Body::empty())
        .expect("build request");

    let response1 = app1.oneshot(request1).await.expect("send request");
    assert_eq!(response1.status(), StatusCode::OK);
    let body1 = body_to_bytes(response1.into_body()).await;
    assert_eq!(body1, firmware.bytes);

    // Second request - should hit cache (same firmware manager)
    let app2 = create_app(Arc::clone(&fm));
    let request2 = Request::builder()
        .uri("/firmware?device=device-cache")
        .method("GET")
        .body(Body::empty())
        .expect("build request");

    let response2 = app2.oneshot(request2).await.expect("send request");
    assert_eq!(response2.status(), StatusCode::OK);
    let body2 = body_to_bytes(response2.into_body()).await;
    assert_eq!(body2, firmware.bytes);

    // Both should return the same data
    assert_eq!(body1, body2, "Cached response should match original");
    assert_eq!(
        registry
            .request_count("/v2/device-cache/manifests/1.0.0")
            .await,
        2,
        "Read the mutable tag exactly once per refresh"
    );
    assert_eq!(
        registry
            .request_count(&format!("/v2/device-cache/blobs/{}", firmware.digest))
            .await,
        1,
        "Reuse the cached blob if the manifest digest matches"
    );
}

/// Concurrent requests for the same device should trigger only one registry fetch.
#[tokio::test]
async fn test_thundering_herd_protection() {
    init_tracing();

    let blob_fetch_count = Arc::new(AtomicUsize::new(0));
    let firmware = TestFirmware::new("device-herd", "1.0.0", b"thundering herd firmware");

    let registry = MockRegistryBuilder::new()
        .await
        .with_firmware_delayed(
            firmware.clone(),
            Duration::from_millis(50),
            Arc::clone(&blob_fetch_count),
        )
        .await
        .build()
        .await;

    let fm = registry.firmware_manager();
    let num_concurrent_requests = 10;
    let mut join_set = JoinSet::new();

    for _ in 0..num_concurrent_requests {
        let fm_clone = Arc::clone(&fm);
        let device_id = firmware.device_id.clone();
        join_set.spawn(async move { fm_clone.get_firmware(&device_id).await });
    }

    let mut results = Vec::new();
    while let Some(result) = join_set.join_next().await {
        results.push(result);
    }

    for (i, result) in results.iter().enumerate() {
        let fw = result
            .as_ref()
            .expect("task should not panic")
            .as_ref()
            .expect("request should succeed");

        assert_eq!(
            fw.binary.as_ref(),
            firmware.bytes.as_slice(),
            "Request {i} should get correct firmware"
        );
    }

    let actual_fetches = blob_fetch_count.load(Ordering::SeqCst);
    assert_eq!(
        actual_fetches, 1,
        "Blob endpoint should be called exactly once, but was called {actual_fetches} times"
    );
    assert_eq!(registry.request_count("/v2/device-herd/tags/list").await, 1);
}

#[tokio::test]
async fn cancelled_request_does_not_block_waiters() {
    let blob_fetch_count = Arc::new(AtomicUsize::new(0));
    let registry = MockRegistryBuilder::new()
        .await
        .with_firmware_delayed(
            TestFirmware::new("device", "1.0.0", b"firmware"),
            Duration::from_millis(500),
            Arc::clone(&blob_fetch_count),
        )
        .await
        .build()
        .await;
    let fm = registry.firmware_manager();
    let first = tokio::spawn({
        let fm = Arc::clone(&fm);
        async move { fm.get_firmware("device").await }
    });

    tokio::time::timeout(Duration::from_secs(3), async {
        while blob_fetch_count.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("initial request reached the blob fetch");
    first.abort();
    assert!(first.await.expect_err("request cancelled").is_cancelled());

    let firmware = tokio::time::timeout(Duration::from_secs(3), fm.get_firmware("device"))
        .await
        .expect("next request must not hang")
        .expect("next request must get firmware");
    assert_eq!(firmware.binary.as_ref(), b"firmware");
    assert_eq!(blob_fetch_count.load(Ordering::SeqCst), 1);
}

/// A refresh must not reuse a fetch that listed tags before the registry changed.
#[tokio::test]
async fn refresh_does_not_join_stale_in_flight_fetch() {
    let newest = TestFirmware::new("device", "2.0.0", b"new");
    let registry = MockRegistryBuilder::new()
        .await
        .with_firmware(TestFirmware::new("device", "1.0.0", b"old"))
        .await
        .with_firmware(newest.clone())
        .await
        .build()
        .await;
    // The first tag listing is slow and predates the 2.0.0 push.
    Mock::given(method("GET"))
        .and(path("/v2/device/tags/list"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"name": "device", "tags": ["1.0.0"]}))
                .set_delay(Duration::from_millis(500)),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(registry.server())
        .await;
    let fm = registry.firmware_manager();

    let stale = tokio::spawn({
        let fm = Arc::clone(&fm);
        async move { fm.get_firmware("device").await }
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while registry.request_count("/v2/device/tags/list").await == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("first fetch listed tags");

    let fresh = fm.refresh_firmware("device").await.unwrap();
    assert_eq!(fresh.version.to_string(), "2.0.0");
    assert_eq!(stale.await.unwrap().unwrap().version.to_string(), "1.0.0");
    let cached = fm.get_firmware("device").await.unwrap();
    assert!(Arc::ptr_eq(&fresh, &cached));
    assert_eq!(
        registry
            .request_count(&format!("/v2/device/blobs/{}", newest.digest))
            .await,
        1
    );
}

#[tokio::test]
async fn equal_versions_prefer_unprefixed_tag() {
    for tags in [["v1.0.0", "1.0.0"], ["1.0.0", "v1.0.0"]] {
        let registry = MockRegistryBuilder::new()
            .await
            .with_firmware(TestFirmware::new("device", tags[0], tags[0].as_bytes()))
            .await
            .with_firmware(TestFirmware::new("device", tags[1], tags[1].as_bytes()))
            .await
            .build()
            .await;
        let firmware = registry
            .firmware_manager()
            .get_firmware("device")
            .await
            .unwrap();
        assert_eq!(firmware.binary.as_ref(), b"1.0.0", "tag order {tags:?}");
    }
}

#[tokio::test]
async fn image_index_resolves_child_manifest_by_digest() {
    let registry = MockRegistryBuilder::new()
        .await
        .with_indexed_firmware(TestFirmware::new("indexed", "1.0.0", b"indexed firmware"))
        .await
        .build()
        .await;

    let firmware = registry
        .firmware_manager()
        .get_firmware("indexed")
        .await
        .unwrap();
    assert_eq!(firmware.binary.as_ref(), b"indexed firmware");
}

#[tokio::test]
async fn registry_failures_return_bad_gateway_for_both_endpoints() {
    let registry = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&registry)
        .await;
    for (device, status) in [("offline", 503), ("unauthorized", 401)] {
        Mock::given(method("GET"))
            .and(path(format!("/v2/test/{device}/tags/list")))
            .respond_with(ResponseTemplate::new(status))
            .expect(2)
            .mount(&registry)
            .await;
    }
    let fm = FirmwareManager::new(
        registry.uri(),
        "user".into(),
        "pass".into(),
        true,
        "test/",
        None,
    )
    .expect("HTTP registry URL with scheme and repository prefix");
    let app = create_app(Arc::new(fm));

    for endpoint in ["version", "firmware"] {
        for device in ["offline", "unauthorized"] {
            let request = Request::builder()
                .uri(format!("/{endpoint}?device={device}"))
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        }
    }
}

#[test]
fn registry_address_is_validated_at_startup() {
    let manager =
        |url| FirmwareManager::new(url, String::new(), String::new(), false, "test", None);
    assert!(manager("https://registry.example.com:8443/").is_ok());
    let error = manager("http://registry.example.com").err().unwrap();
    assert!(error.to_string().contains("--registry-insecure"), "{error}");
    assert!(manager("https://registry.example.com/another-prefix").is_err());
    assert!(manager("https://registry.example.com:bad").is_err());
}
