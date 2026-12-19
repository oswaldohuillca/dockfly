use std::time::{Duration, UNIX_EPOCH};

use dockfly::auth::{self, Signer, totp};
use dockfly::secrets::SecretBox;
use dockfly::store::{Store, user};
use sea_orm::EntityTrait;

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/go-v0.9.0");
const TOTP_SECRET: &str = "D5S3TU2ED5EHV27SYSOG3I6ACYTBYN2V";

async fn admin() -> user::Model {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("dockfly.db");
    std::fs::copy(format!("{FIXTURE}/dockfly.db"), &db).unwrap();
    let store = Store::open(&db).await.unwrap();
    user::Entity::find().one(store.db()).await.unwrap().unwrap()
}

#[tokio::test]
async fn opens_go_encrypted_totp_secret() {
    let key = std::fs::read(format!("{FIXTURE}/encryption.key")).unwrap();
    let plain = SecretBox::new(&key).unwrap().open(&admin().await.totp_secret_enc.unwrap()).unwrap();
    assert_eq!(String::from_utf8(plain).unwrap(), TOTP_SECRET);
    let code = totp::generate(TOTP_SECRET, 1_800_000_000);
    assert_eq!(totp::verify(TOTP_SECRET, &code, 1_800_000_000, 0), Some(1_800_000_000 / 30));
}

#[test]
fn verifies_go_session_cookie() {
    let signer = Signer::new(std::fs::read(format!("{FIXTURE}/secret.key")).unwrap());
    let token = "1.0.1798243253.BaRChb2DhA-sY5R-KOMAKOFGMViw_CSg0yImVsTGbjA";
    // Clock fixed before the token's expiry so the test outlives it.
    let at = UNIX_EPOCH + Duration::from_secs(1_798_000_000);
    assert_eq!(signer.verify_at(token, at), Ok((1, 0)));
    assert!(signer.verify_at(&token.replacen("1.0.", "2.0.", 1), at).is_err());
    assert!(signer.verify_at(token, UNIX_EPOCH + Duration::from_secs(1_798_243_254)).is_err());
}

#[tokio::test]
async fn checks_go_bcrypt_hash() {
    let u = admin().await;
    assert!(auth::check_password(&u.password_hash, "fixture-password-1"));
    assert!(!auth::check_password(&u.password_hash, "fixture-password-2"));
}
