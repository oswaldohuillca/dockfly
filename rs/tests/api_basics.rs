mod common;

use reqwest::{Method, StatusCode};
use serde_json::Value;

const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
    img-src 'self' data:; font-src 'self'; connect-src 'self'; \
    frame-ancestors 'none'; base-uri 'none'; object-src 'none'";

#[tokio::test]
async fn unknown_api_route_is_json_404() {
    let app = common::start().await;
    for path in ["/api/nope", "/api", "/api/"] {
        let r = app
            .client
            .get(format!("{}{path}", app.base))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{path}");
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["code"], "route_not_found");
        assert_eq!(body["error"], "Route not found");
    }
}

#[tokio::test]
async fn api_responses_are_not_cached() {
    let app = common::start().await;
    let r = app
        .client
        .get(format!("{}/api/nope", app.base))
        .send()
        .await
        .unwrap();
    let cc = r.headers()["cache-control"].to_str().unwrap();
    assert!(cc.contains("no-store"), "{cc}");
}

#[tokio::test]
async fn security_headers_present() {
    let app = common::start().await;
    for path in ["/api/nope", "/"] {
        let r = app
            .client
            .get(format!("{}{path}", app.base))
            .send()
            .await
            .unwrap();
        let h = r.headers();
        assert_eq!(h["x-frame-options"], "DENY");
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert_eq!(h["referrer-policy"], "no-referrer");
        assert_eq!(h["content-security-policy"], CSP);
        assert!(h.get("strict-transport-security").is_none());
    }
    let r = app
        .client
        .get(format!("{}/api/nope", app.base))
        .header("X-Forwarded-Proto", "https")
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.headers()["strict-transport-security"],
        "max-age=31536000; includeSubDomains"
    );
}

#[tokio::test]
async fn non_json_post_is_415() {
    let app = common::start().await;
    let r = app
        .client
        .post(format!("{}/api/auth/login", app.base))
        .header("Content-Type", "text/plain")
        .body("a=b")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "json_required");

    // An upload needs both the multipart type and the marker header.
    let post = |upload: Option<&str>| {
        let mut r = app
            .client
            .post(format!("{}/api/nope", app.base))
            .header("Content-Type", "multipart/form-data; boundary=x")
            .body("--x--");
        if let Some(v) = upload {
            r = r.header("X-Dockfly-Upload", v);
        }
        r.send()
    };
    assert_eq!(
        post(None).await.unwrap().status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(
        post(Some("1")).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn cross_site_post_is_rejected() {
    let app = common::start().await;
    let post = |headers: &[(&str, &str)]| {
        let mut r = app
            .client
            .request(Method::POST, format!("{}/api/apps/1/stop", app.base));
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        async move { r.send().await.unwrap().status() }
    };
    for site in ["cross-site", "same-site"] {
        let both = [
            ("Sec-Fetch-Site", site),
            ("Origin", "https://evil.example.com"),
        ];
        assert_eq!(post(&both).await, StatusCode::FORBIDDEN, "{site}");
    }
    // Old browsers: no Sec-Fetch-Site, Origin does not match Host.
    let old = [
        ("Origin", "https://evil.example"),
        ("Host", "panel.example"),
    ];
    assert_eq!(post(&old).await, StatusCode::FORBIDDEN);

    // The panel itself and non-browser clients get through (404: no such route).
    assert_eq!(
        post(&[("Sec-Fetch-Site", "same-origin")]).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(post(&[]).await, StatusCode::NOT_FOUND);
    let same = [
        ("Origin", "https://panel.example"),
        ("Host", "panel.example"),
    ];
    assert_eq!(post(&same).await, StatusCode::NOT_FOUND);
    // GET is never filtered.
    let r = app
        .client
        .get(format!("{}/api/nope", app.base))
        .header("Sec-Fetch-Site", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn spa_fallback_and_assets() {
    let app = common::start().await;
    let r = app
        .client
        .get(format!("{}/apps/3", app.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(
        r.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert_eq!(r.headers()["cache-control"], "no-cache");
    assert!(
        r.text()
            .await
            .unwrap()
            .to_lowercase()
            .contains("<!doctype html>")
    );

    let r = app
        .client
        .get(format!("{}/favicon.svg", app.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["content-type"], "image/svg+xml");
}

#[tokio::test]
async fn seeded_data_dir_opens() {
    let app = common::start_seeded().await;
    let r = app
        .client
        .get(format!("{}/api/nope", app.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn handler_panic_is_json_500() {
    let app = common::start_with_routes(
        axum::Router::new().route("/boom", axum::routing::get(|| async { panic!("boom") })),
    )
    .await;
    let r = app
        .client
        .get(format!("{}/api/boom", app.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(r.headers()["x-frame-options"], "DENY");
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["code"], "internal_error");
    // The server survives.
    let r = app
        .client
        .get(format!("{}/api/nope", app.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn numeric_params_are_numbers() {
    let app = common::start().await;
    let r = app
        .client
        .post(format!("{}/api/setup", app.base))
        .json(&serde_json::json!({"name": "A", "email": "a@b.c", "password": "short"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["code"], "password_too_short");
    assert_eq!(body["params"]["min"], 8);
    assert!(body["error"].as_str().unwrap().contains('8'), "{body}");
}

#[tokio::test]
async fn handler_cache_headers_win() {
    let app = common::start_with_routes(
        axum::Router::new()
            .route("/own", axum::routing::get(|| async { ([("cache-control", "no-cache")], "x") }))
            .route("/plain", axum::routing::get(|| async { "x" })),
    )
    .await;
    let get = |p: &str| app.client.get(format!("{}/api{p}", app.base)).send();
    let own = get("/own").await.unwrap();
    assert_eq!(own.headers()["cache-control"], "no-cache");
    assert_eq!(own.headers()["pragma"], "no-cache"); // the missing ones still arrive
    let plain = get("/plain").await.unwrap();
    assert!(plain.headers()["cache-control"].to_str().unwrap().contains("no-store"));
}
