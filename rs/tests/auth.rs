mod common;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::routing::{get, post};
use dockfly::auth::totp;
use reqwest::header::{COOKIE, SET_COOKIE};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;
const FIXTURE_TOTP: &str = "D5S3TU2ED5EHV27SYSOG3I6ACYTBYN2V";

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

fn anon() -> Client {
    dockfly::install_crypto_provider();
    Client::builder().cookie_store(true).build().unwrap()
}

async fn send(c: &Client, app: &common::TestApp, m: Method, path: &str, body: &str) -> (StatusCode, Value) {
    let mut r = c.request(m, format!("{}{path}", app.base));
    if !body.is_empty() {
        r = r.header("content-type", "application/json").body(body.to_string());
    }
    let r = r.send().await.unwrap();
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn post_json(app: &common::TestApp, path: &str, body: &str) -> (StatusCode, Value) {
    send(&app.client, app, Method::POST, path, body).await
}

async fn get_json(app: &common::TestApp, path: &str) -> (StatusCode, Value) {
    send(&app.client, app, Method::GET, path, "").await
}

fn authed_routes() -> axum::Router<dockfly::api::AppState> {
    axum::Router::new()
        .route("/proxy-hosts", get(|| async { "[]" }))
        .route("/sites", get(|| async { "[]" }).post(|| async { "{}" }))
}

#[tokio::test]
async fn auth_flow() {
    let app = common::start_with_authed_routes(axum::Router::new(), authed_routes()).await;
    assert_eq!(get_json(&app, "/api/proxy-hosts").await.0, StatusCode::UNAUTHORIZED);
    let (code, body) = get_json(&app, "/api/setup").await;
    assert_eq!((code, &body["needs_setup"], &body["setup_code_required"]), (StatusCode::OK, &json!(true), &json!(false)));
    let (code, body) = post_json(&app, "/api/setup", ADMIN).await;
    assert_eq!(code, StatusCode::CREATED);
    assert_eq!(body["role"], "admin");
    assert_eq!(body["totp_enabled"], false);
    assert!(body.get("password_hash").is_none() && body.get("session_version").is_none());
    assert!(body["created_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(post_json(&app, "/api/setup", ADMIN).await.0, StatusCode::CONFLICT);
    let (code, body) = get_json(&app, "/api/auth/me").await;
    assert_eq!((code, &body["email"]), (StatusCode::OK, &json!("admin@test.com")));
    assert_eq!(get_json(&app, "/api/proxy-hosts").await.0, StatusCode::OK);

    let other = anon();
    let login = |email: &str, pw: &str| json!({"email": email, "password": pw}).to_string();
    let l = |b: String| {
        let (o, app) = (&other, &app);
        async move { send(o, app, Method::POST, "/api/auth/login", &b).await }
    };
    let (code, body) = l(login("admin@test.com", "wrong")).await;
    assert_eq!((code, &body["code"]), (StatusCode::UNAUTHORIZED, &json!("bad_credentials")));
    assert_eq!(l(login("nadie@test.com", "x")).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(l(login("ADMIN@test.com", "secret123")).await.0, StatusCode::OK);
}

#[tokio::test]
async fn unknown_api_route_stays_404_for_anonymous() {
    let app = common::start_with_authed_routes(axum::Router::new(), authed_routes()).await;
    assert_eq!(get_json(&app, "/api/does-not-exist").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn routing_errors_are_json() {
    let app = common::start().await;
    for (m, path) in [(Method::PATCH, "/api/setup"), (Method::DELETE, "/api/setup")] {
        let (code, body) = send(&app.client, &app, m, path, "{}").await;
        assert_eq!(code, StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert_eq!(body["code"], "method_not_allowed");
        assert_eq!(body["error"], "Method not allowed");
    }
    // An HTML form on another site can't send JSON: that blocks CSRF.
    let r = app
        .client
        .post(format!("{}/api/auth/login", app.base))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("a=b")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn setup_validates_input() {
    let app = common::start().await;
    for (body, code) in [
        (r#"{"name":" ","email":"a@b.c","password":"secret123"}"#, "name_required"),
        (r#"{"name":"A","email":"nope","password":"secret123"}"#, "invalid_email"),
        (r#"{"name":"A","email":"a@b.c","password":"short"}"#, "password_too_short"),
        (r#"{"name":"A","email":"a@b.c","password":"secret123","extra":1}"#, "invalid_json"),
    ] {
        let (status, b) = post_json(&app, "/api/setup", body).await;
        assert_eq!((status, &b["code"]), (StatusCode::BAD_REQUEST, &json!(code)), "{body}");
    }
    let (_, b) = post_json(&app, "/api/setup", r#"{"name":"A","email":"a@b.c","password":"x"}"#).await;
    assert_eq!(b["error"], "The password must be at least 8 characters long");
    assert_eq!(b["params"]["min"], "8");
    // Go's bcrypt refuses passwords over 72 bytes, which surfaces as an internal error.
    let long = |n: usize| json!({"name":"A","email":"a@b.c","password":"p".repeat(n)}).to_string();
    let (status, b) = post_json(&app, "/api/setup", &long(73)).await;
    assert_eq!((status, &b["code"]), (StatusCode::INTERNAL_SERVER_ERROR, &json!("internal_error")));
    assert_eq!(get_json(&app, "/api/setup").await.1["needs_setup"], true);
    assert_eq!(post_json(&app, "/api/setup", &long(72)).await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn setup_requires_the_code_when_prepared() {
    let app = common::start_with_setup_token().await;
    let code = std::fs::read_to_string(app.dir.path().join("setup-token")).unwrap();
    let code = code.trim().to_string();
    let parts: Vec<_> = code.split('-').collect();
    assert_eq!(parts.len(), 4);
    assert!(parts.iter().all(|p| p.len() == 6 && p.chars().all(|c| c.is_ascii_lowercase() || ('2'..='7').contains(&c))));
    assert_eq!(get_json(&app, "/api/setup").await.1["setup_code_required"], true);

    let with = |t: &str| json!({"name":"A","email":"a@b.c","password":"secret123","setup_token":t}).to_string();
    let (status, b) = post_json(&app, "/api/setup", &with("nope")).await;
    assert_eq!((status, &b["code"]), (StatusCode::FORBIDDEN, &json!("setup_token_invalid")));
    assert_eq!(post_json(&app, "/api/setup", ADMIN).await.0, StatusCode::FORBIDDEN);
    // Case and spaces are ignored.
    let typed = format!(" {} ", code.to_uppercase().replace('-', " - "));
    assert_eq!(post_json(&app, "/api/setup", &with(&typed)).await.0, StatusCode::CREATED);
    assert!(!app.dir.path().join("setup-token").exists());
    assert_eq!(get_json(&app, "/api/setup").await.1["setup_code_required"], false);
}

#[tokio::test]
async fn session_cookie_attributes_logout_and_revocation() {
    let app = common::start().await;
    let login = r#"{"email":"admin@test.com","password":"secret123"}"#;
    let r = app.client.post(format!("{}/api/setup", app.base)).header("content-type", "application/json").body(ADMIN).send().await.unwrap();
    let c = r.headers()[SET_COOKIE].to_str().unwrap().to_string();
    assert!(c.starts_with("dockfly_session="), "{c}");
    for part in ["Path=/", "HttpOnly", "SameSite=Strict", "Expires="] {
        assert!(c.contains(part), "{c}");
    }
    assert!(!c.contains("Secure"), "{c}");

    // Behind HTTPS (X-Forwarded-Proto) it is Secure; the __Host- name needs the proxy on.
    let r = reqwest::Client::new()
        .post(format!("{}/api/auth/login", app.base))
        .header("content-type", "application/json")
        .header("x-forwarded-proto", "https")
        .body(login)
        .send()
        .await
        .unwrap();
    let secure = r.headers()[SET_COOKIE].to_str().unwrap().to_string();
    assert!(secure.starts_with("dockfly_session=") && secure.contains("; Secure"), "{secure}");
    let secure_pair = secure.split(';').next().unwrap().to_string();
    let me = |cookie: String| {
        let app = &app;
        async move {
            reqwest::Client::new()
                .get(format!("{}/api/auth/me", app.base))
                .header(COOKIE, cookie)
                .header("x-forwarded-proto", "https")
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(me(secure_pair.clone()).await, StatusCode::OK);
    // A cookie with a tampered signature is no good.
    assert_eq!(me(format!("{secure_pair}x")).await, StatusCode::UNAUTHORIZED);

    let r = app.client.post(format!("{}/api/auth/logout", app.base)).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let cleared = r.headers()[SET_COOKIE].to_str().unwrap();
    assert!(cleared.starts_with("dockfly_session=;") && cleared.contains("Max-Age=0"), "{cleared}");
    assert_eq!(get_json(&app, "/api/auth/me").await.0, StatusCode::UNAUTHORIZED);
    // Logging out closes every session of the user, including the other cookie.
    assert_eq!(me(secure_pair).await, StatusCode::UNAUTHORIZED);
    // Logging out without a session is not an error.
    assert_eq!(post_json(&app, "/api/auth/logout", "").await.0, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn go_admin_logs_in() {
    let app = common::start_seeded().await;
    let (code, b) = post_json(&app, "/api/auth/login", r#"{"email":"admin@example.com","password":"fixture-password-1"}"#).await;
    assert_eq!((code, &b["two_factor"]), (StatusCode::OK, &json!(true)));
    let ticket = b["ticket"].as_str().unwrap().to_string();
    assert_eq!(get_json(&app, "/api/auth/me").await.0, StatusCode::UNAUTHORIZED);

    let body = json!({"ticket": ticket, "code": totp::generate(FIXTURE_TOTP, now())}).to_string();
    let (code, b) = post_json(&app, "/api/auth/login/2fa", &body).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    assert_eq!((&b["user"]["email"], &b["used_recovery_code"], &b["recovery_codes_left"]), (&json!("admin@example.com"), &json!(false), &json!(0)));
    let (code, b) = get_json(&app, "/api/auth/me").await;
    assert_eq!((code, &b["email"], &b["name"], &b["role"], &b["totp_enabled"]), (StatusCode::OK, &json!("admin@example.com"), &json!("Fixture Admin"), &json!("admin"), &json!(true)));
}

#[tokio::test]
async fn go_session_cookie_and_api_token_work() {
    let app = common::start_seeded().await;
    // The Go-issued cookie verifies with the fixture's secret.key; the clock is fixed because
    // the cookie expires (2026-12-26 00:00:53 UTC). Fresh cookies are checked over HTTP elsewhere.
    let signer = dockfly::auth::Signer::load_or_create(&app.dir.path().join("secret.key")).unwrap();
    let go_cookie = "1.0.1798243253.BaRChb2DhA-sY5R-KOMAKOFGMViw_CSg0yImVsTGbjA";
    let before_expiry = UNIX_EPOCH + Duration::from_secs(1798243253 - 3600);
    assert_eq!(signer.verify_at(go_cookie, before_expiry), Ok((1, 0)));
    assert!(signer.verify_at(go_cookie, before_expiry + Duration::from_secs(7200)).is_err());
    assert!(signer.verify_at(&go_cookie.replacen("1.0.", "2.0.", 1), before_expiry).is_err());
    let token = "dfy_c2c2d35cf82f11e2b68a18bd5a71cf0a6437cbd7bbaa06af";
    let (c, tok) = (anon(), format!("Bearer {token}"));
    let get = |path: &'static str, auth: String| {
        let (app, c) = (&app, &c);
        async move {
            let r = c.get(format!("{}{path}", app.base)).header("authorization", auth).send().await.unwrap();
            (r.status(), r.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    // The panel's own endpoints are closed to tokens.
    let (code, b) = get("/api/auth/me", tok.clone()).await;
    assert_eq!((code, &b["code"]), (StatusCode::FORBIDDEN, &json!("panel_only")));
    for bad in [format!("Bearer {token}0"), "Bearer nope".into(), format!("bearer {token}"), "Basic abc".into()] {
        let (code, b) = get("/api/auth/me", bad.clone()).await;
        assert_eq!((code, &b["code"]), (StatusCode::UNAUTHORIZED, &json!("invalid_api_token")), "{bad}");
    }
}

#[tokio::test]
async fn seeded_api_token_reads_and_writes_as_admin() {
    // The test routes stand in for the routes later tasks add.
    let app = common::start_seeded_with_authed_routes(authed_routes()).await;
    let c = anon();
    let go = |m: Method, path: &'static str| {
        let (app, c) = (&app, &c);
        async move {
            c.request(m, format!("{}{path}", app.base))
                .header("authorization", "Bearer dfy_c2c2d35cf82f11e2b68a18bd5a71cf0a6437cbd7bbaa06af")
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(go(Method::GET, "/api/proxy-hosts").await, StatusCode::OK);
    assert_eq!(go(Method::POST, "/api/sites").await, StatusCode::OK);
    assert_eq!(go(Method::GET, "/api/users").await, StatusCode::FORBIDDEN, "user management is panel-only");
    assert_eq!(go(Method::GET, "/api/nope").await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn login_is_rate_limited_per_ip_and_ignores_spoofed_headers() {
    let app = common::start().await;
    let mut last = StatusCode::OK;
    for i in 0..11 {
        let r = app
            .client
            .post(format!("{}/api/auth/login", app.base))
            .header("content-type", "application/json")
            .header("x-forwarded-for", format!("203.0.113.{}", i % 9 + 1))
            .body(r#"{"email":"a@b.com","password":"x"}"#)
            .send()
            .await
            .unwrap();
        last = r.status();
        if i < 10 {
            assert_eq!(last, StatusCode::UNAUTHORIZED, "attempt {i}");
        } else {
            assert_eq!(r.json::<Value>().await.unwrap()["code"], "too_many_attempts");
        }
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    // The second login step has its own counter.
    let (code, b) = post_json(&app, "/api/auth/login/2fa", r#"{"ticket":"x","code":"1"}"#).await;
    assert_eq!((code, &b["code"]), (StatusCode::UNAUTHORIZED, &json!("login_expired")));
}

#[tokio::test]
async fn unknown_email_takes_bcrypt_time() {
    let app = common::start().await;
    post_json(&app, "/api/setup", ADMIN).await;
    let time = |email: &'static str| {
        let app = &app;
        async move {
            let t = Instant::now();
            let (code, _) = post_json(app, "/api/auth/login", &json!({"email": email, "password": "wrong"}).to_string()).await;
            assert_eq!(code, StatusCode::UNAUTHORIZED);
            t.elapsed()
        }
    };
    time("admin@test.com").await; // warms the dummy hash too
    time("nadie@test.com").await;
    let (known, unknown) = (time("admin@test.com").await, time("nadie@test.com").await);
    assert!(unknown >= known / 2 && unknown > Duration::from_millis(10), "known {known:?}, unknown {unknown:?}");
}

#[tokio::test]
async fn panel_session_is_required_for_post_routes() {
    let app = common::start_with_authed_routes(
        axum::Router::new().route("/open", post(|| async { "ok" })),
        authed_routes(),
    )
    .await;
    assert_eq!(post_json(&app, "/api/open", "{}").await.0, StatusCode::OK);
    assert_eq!(post_json(&app, "/api/sites", "{}").await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn timestamps_are_written_in_gos_format_and_go_ones_read_back() {
    let app = common::start_seeded_with_authed_routes(authed_routes()).await;
    // A Go-written timestamp reads back.
    let (_, b) = post_json(&app, "/api/auth/login", r#"{"email":"admin@example.com","password":"fixture-password-1"}"#).await;
    assert_eq!(b["two_factor"], true);
    let store = dockfly::store::Store::open(&app.dir.path().join("dockfly.db")).await.unwrap();
    let text = |sql: &str| {
        let store = &store;
        let sql = sql.to_string();
        async move {
            use sea_orm::{ConnectionTrait, DbBackend, Statement};
            let row = store.db().query_one_raw(Statement::from_string(DbBackend::Sqlite, sql)).await.unwrap().unwrap();
            row.try_get::<String>("", "t").unwrap()
        }
    };
    assert_eq!(text("SELECT created_at AS t FROM users WHERE id = 1").await, "2026-12-19 00:00:18.643498+00:00");
    let token = "dfy_c2c2d35cf82f11e2b68a18bd5a71cf0a6437cbd7bbaa06af";
    let r = reqwest::Client::new().get(format!("{}/api/proxy-hosts", app.base)).header("authorization", format!("Bearer {token}")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    // Rust-written timestamps (token last use, new user) use the same text format.
    let used = text("SELECT last_used_at AS t FROM api_tokens").await;
    let go_shape = |t: &str| {
        let t = t.strip_suffix("+00:00").unwrap_or("");
        let (d, rest) = t.split_once(' ').unwrap_or(("", ""));
        d.len() == 10 && !d.contains('T') && rest.len() >= 8 && !rest.ends_with('0')
    };
    assert!(go_shape(&used), "{used}");
    let fresh = common::start().await;
    post_json(&fresh, "/api/setup", ADMIN).await;
    let store = dockfly::store::Store::open(&fresh.dir.path().join("dockfly.db")).await.unwrap();
    let created = {
        use sea_orm::{ConnectionTrait, DbBackend, Statement};
        let row = store.db().query_one_raw(Statement::from_string(DbBackend::Sqlite, "SELECT created_at AS t FROM users".to_string())).await.unwrap().unwrap();
        row.try_get::<String>("", "t").unwrap()
    };
    assert!(go_shape(&created), "{created}");
}
