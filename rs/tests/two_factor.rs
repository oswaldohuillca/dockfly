mod common;

use std::time::{SystemTime, UNIX_EPOCH};

use dockfly::auth::totp;
use dockfly::store::Store;
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;
const LOGIN: &str = r#"{"email":"admin@test.com","password":"secret123"}"#;

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

async fn call(c: &Client, app: &common::TestApp, m: Method, path: &str, body: &str) -> (StatusCode, Value) {
    let mut r = c.request(m, format!("{}{path}", app.base));
    if !body.is_empty() {
        r = r.header("content-type", "application/json").body(body.to_string());
    }
    let r = r.send().await.unwrap();
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn post(c: &Client, app: &common::TestApp, path: &str, body: impl ToString) -> (StatusCode, Value) {
    call(c, app, Method::POST, path, &body.to_string()).await
}

fn anon() -> Client {
    dockfly::install_crypto_provider();
    Client::builder().cookie_store(true).build().unwrap()
}

/// Sets up an admin with 2FA enabled; returns the secret and the recovery codes.
async fn admin_with_2fa(app: &common::TestApp) -> (String, Vec<String>) {
    let c = &app.client;
    post(c, app, "/api/setup", ADMIN).await;
    let (_, setup) = post(c, app, "/api/auth/2fa/setup", r#"{"password":"secret123"}"#).await;
    let secret = setup["secret"].as_str().unwrap().to_string();
    let (code, en) = post(c, app, "/api/auth/2fa/enable", json!({"code": totp::generate(&secret, now())})).await;
    assert_eq!(code, StatusCode::OK);
    let codes = en["recovery_codes"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    (secret, codes)
}

#[tokio::test]
async fn two_factor_flow() {
    let app = common::start().await;
    let c = &app.client;
    post(c, &app, "/api/setup", ADMIN).await;

    // Enabling takes the password plus confirming a code from the secret.
    assert_eq!(post(c, &app, "/api/auth/2fa/setup", r#"{"password":"wrong"}"#).await.0, StatusCode::FORBIDDEN);
    let (code, setup) = post(c, &app, "/api/auth/2fa/setup", r#"{"password":"secret123"}"#).await;
    assert_eq!(code, StatusCode::OK);
    assert!(setup["uri"].as_str().unwrap().starts_with("otpauth://totp/Dockfly:admin@test.com?"), "{setup}");
    assert!(setup["qr_svg"].as_str().unwrap().starts_with("<svg"));
    let secret = setup["secret"].as_str().unwrap().to_string();
    assert_eq!(call(c, &app, Method::GET, "/api/auth/2fa", "").await.1["enabled"], false);
    assert_eq!(post(c, &app, "/api/auth/2fa/enable", r#"{"code":"000000"}"#).await.0, StatusCode::BAD_REQUEST);
    let t0 = now();
    let (code, en) = post(c, &app, "/api/auth/2fa/enable", json!({"code": totp::generate(&secret, t0)})).await;
    assert_eq!((code, en["recovery_codes"].as_array().map(|a| a.len())), (StatusCode::OK, Some(10)));
    let recovery = en["recovery_codes"][0].as_str().unwrap().to_string();
    let (_, st) = call(c, &app, Method::GET, "/api/auth/2fa", "").await;
    assert_eq!((&st["enabled"], &st["recovery_codes_left"]), (&json!(true), &json!(10)));

    // Login: the password alone no longer grants a session.
    let a = anon();
    let (code, step1) = post(&a, &app, "/api/auth/login", LOGIN).await;
    assert_eq!((code, &step1["two_factor"]), (StatusCode::OK, &json!(true)));
    assert_eq!(call(&a, &app, Method::GET, "/api/auth/me", "").await.0, StatusCode::UNAUTHORIZED);
    let ticket = step1["ticket"].as_str().unwrap();
    let second = |code: String| json!({"ticket": ticket, "code": code});
    assert_eq!(post(&a, &app, "/api/auth/login/2fa", second("123456".into())).await.0, StatusCode::UNAUTHORIZED);
    // The code used to enable it is spent: wait for the next one.
    let (code, b) = post(&a, &app, "/api/auth/login/2fa", second(totp::generate(&secret, t0))).await;
    assert_eq!((code, &b["code"]), (StatusCode::UNAUTHORIZED, &json!("wrong_2fa_code")));
    let next = totp::generate(&secret, t0 + 30);
    let (code, body) = post(&a, &app, "/api/auth/login/2fa", second(next.clone())).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(call(&a, &app, Method::GET, "/api/auth/me", "").await.0, StatusCode::OK);

    // A recovery code works once.
    let r = anon();
    let (_, step1) = post(&r, &app, "/api/auth/login", LOGIN).await;
    let (code, body) = post(&r, &app, "/api/auth/login/2fa", json!({"ticket": step1["ticket"], "code": recovery.to_uppercase()})).await;
    assert_eq!((code, &body["used_recovery_code"], &body["recovery_codes_left"]), (StatusCode::OK, &json!(true), &json!(9)));
    let (_, step1) = post(&r, &app, "/api/auth/login", LOGIN).await;
    let (code, _) = post(&r, &app, "/api/auth/login/2fa", json!({"ticket": step1["ticket"], "code": recovery})).await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);

    // An expired or forged ticket is no good; the panel keys off login_expired.
    let (code, b) = post(&r, &app, "/api/auth/login/2fa", json!({"ticket": "mfa.1.1.AAAA", "code": next})).await;
    assert_eq!((code, &b["code"]), (StatusCode::UNAUTHORIZED, &json!("login_expired")));

    // Regenerating recovery codes asks for the password.
    assert_eq!(post(c, &app, "/api/auth/2fa/recovery-codes", r#"{"password":"wrong"}"#).await.0, StatusCode::FORBIDDEN);
    let (code, b) = post(c, &app, "/api/auth/2fa/recovery-codes", r#"{"password":"secret123"}"#).await;
    assert_eq!((code, b["recovery_codes"].as_array().map(|a| a.len())), (StatusCode::OK, Some(10)));
    let fresh = b["recovery_codes"][1].as_str().unwrap().to_string();

    // Disabling asks for the password and a valid code.
    assert_eq!(post(c, &app, "/api/auth/2fa/disable", r#"{"password":"wrong"}"#).await.0, StatusCode::FORBIDDEN);
    assert_eq!(post(c, &app, "/api/auth/2fa/disable", r#"{"password":"secret123","code":"000000"}"#).await.0, StatusCode::UNAUTHORIZED);
    let (code, _) = post(c, &app, "/api/auth/2fa/disable", json!({"password":"secret123","code": fresh})).await;
    assert_eq!(code, StatusCode::NO_CONTENT);
    let (_, body) = post(&anon(), &app, "/api/auth/login", LOGIN).await;
    assert_ne!(body["two_factor"], json!(true), "once disabled, the password alone is enough");
    assert_eq!(post(c, &app, "/api/auth/2fa/recovery-codes", r#"{"password":"secret123"}"#).await.1["code"], "two_factor_not_enabled");
}

#[tokio::test]
async fn enable_needs_setup_first() {
    let app = common::start().await;
    post(&app.client, &app, "/api/setup", ADMIN).await;
    let (code, b) = post(&app.client, &app, "/api/auth/2fa/enable", r#"{"code":"123456"}"#).await;
    assert_eq!((code, &b["code"]), (StatusCode::BAD_REQUEST, &json!("two_factor_setup_required")));
    post(&app.client, &app, "/api/auth/2fa/setup", r#"{"password":"secret123"}"#).await;
    let (_, b) = post(&app.client, &app, "/api/auth/2fa/enable", r#"{"code":"000000"}"#).await;
    assert_eq!(b["code"], "two_factor_wrong_setup_code");
}

#[tokio::test]
async fn two_factor_requires_a_session() {
    let app = common::start().await;
    assert_eq!(post(&app.client, &app, "/api/auth/2fa/setup", r#"{"password":"x"}"#).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(call(&app.client, &app, Method::GET, "/api/auth/2fa", "").await.0, StatusCode::UNAUTHORIZED);
}

/// After too many wrong codes the user's second step is locked, even from other IPs.
#[tokio::test]
async fn two_factor_lockout_and_reset() {
    let app = common::start().await;
    let (secret, _) = admin_with_2fa(&app).await;
    let c = &app.client;
    let (_, step1) = post(&anon(), &app, "/api/auth/login", LOGIN).await;
    let ticket = step1["ticket"].clone();
    // The per-IP limit is 10 per counter, so split the 10 wrong codes between two counters.
    for _ in 0..5 {
        assert_eq!(post(&anon(), &app, "/api/auth/login/2fa", json!({"ticket": ticket, "code": "000000"})).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(post(c, &app, "/api/auth/2fa/disable", r#"{"password":"secret123","code":"000000"}"#).await.0, StatusCode::UNAUTHORIZED);
    }
    let good = totp::generate(&secret, now() + 30);
    let (code, b) = post(&anon(), &app, "/api/auth/login/2fa", json!({"ticket": ticket, "code": good})).await;
    assert_eq!((code, &b["code"]), (StatusCode::TOO_MANY_REQUESTS, &json!("too_many_wrong_codes")));

    let store = Store::open(&app.dir.path().join("dockfly.db")).await.unwrap();
    dockfly::api::two_factor::reset_2fa(&store, " ADMIN@test.com ").await.unwrap();
    assert!(dockfly::api::two_factor::reset_2fa(&store, "nobody@test.com").await.is_err());
    let (_, body) = post(&anon(), &app, "/api/auth/login", LOGIN).await;
    assert_ne!(body["two_factor"], json!(true), "reset-2fa must turn it off");
}
