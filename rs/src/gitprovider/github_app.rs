//! The GitHub App, created through the manifest flow: Dockfly describes the app (permissions,
//! webhook, return URLs), GitHub creates it in the user's account with one click and returns its
//! credentials. Every Dockfly installation gets its own app without anyone filling in forms.
//!
//! <https://docs.github.com/apps/sharing-github-apps/registering-a-github-app-from-a-manifest>

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, TimeDelta, Utc};
use reqwest::Method;
use ring::signature::RsaKeyPair;
use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::pem::PemObject;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::http::{Client, parse_http_url, path_escape, query_escape, segment};
use super::{Error, GITHUB, Options};

/// GitHub's web and API URLs, or those of GitHub Enterprise when `enterprise` is not empty.
pub fn github_web_urls(enterprise: &str) -> Result<(String, String), Error> {
    let raw = enterprise.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Ok(("https://github.com".into(), "https://api.github.com".into()));
    }
    let mut u = parse_http_url(raw).ok_or_else(|| Error::Other(format!("invalid GitHub Enterprise URL: {raw:?}")))?;
    u.set_path("");
    let web = u.as_str().trim_end_matches('/');
    Ok((web.into(), format!("{web}/api/v3")))
}

/// Describes the GitHub App that is about to be created.
#[derive(Serialize)]
pub struct Manifest {
    pub name: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_attributes: Option<ManifestHook>,
    pub redirect_url: String,
    pub setup_url: String,
    pub setup_on_update: bool,
    pub public: bool,
    pub default_permissions: BTreeMap<&'static str, &'static str>,
    pub default_events: Vec<&'static str>,
}

#[derive(Serialize)]
pub struct ManifestHook {
    pub url: String,
    pub active: bool,
}

impl Manifest {
    /// `panel_url` is the address the browser opens the panel with (the browser follows the
    /// redirects, so even localhost works); `hook_url` is the public URL for the webhooks, or empty
    /// if Dockfly is not reachable from the internet.
    pub fn new(name: &str, panel_url: &str, hook_url: &str) -> Manifest {
        Manifest {
            name: name.into(),
            url: panel_url.into(),
            hook_attributes: (!hook_url.is_empty()).then(|| ManifestHook { url: hook_url.into(), active: true }),
            redirect_url: format!("{panel_url}/api/git/github/manifest"),
            setup_url: format!("{panel_url}/api/git/github/setup"),
            setup_on_update: true,
            // Public so it can be installed on any account or organization, not only the one that
            // created it. Installing it grants nothing to this panel: the setup callback only
            // accepts installations it started.
            public: true,
            // Read-only on the code: Dockfly only marks the commits with the result of the build.
            default_permissions: BTreeMap::from([("contents", "read"), ("metadata", "read"), ("statuses", "write")]),
            default_events: vec!["push"],
        }
    }
}

/// Where the browser POSTs the manifest. With `org`, the app belongs to that organization.
pub fn manifest_form_url(web_url: &str, org: &str, state: &str) -> String {
    let path = if org.is_empty() { String::new() } else { format!("/organizations/{}", path_escape(org)) };
    format!("{web_url}{path}/settings/apps/new?state={}", query_escape(state))
}

/// The GitHub screen for picking an account or organization and the repositories.
pub fn install_url(web_url: &str, slug: &str, state: &str) -> String {
    let query = if state.is_empty() { String::new() } else { format!("?state={}", query_escape(state)) };
    format!("{web_url}/apps/{}/installations/new{query}", path_escape(slug))
}

/// What GitHub returns when the app is created. Never `Debug`: it holds the secrets.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct AppCredentials {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub html_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub webhook_secret: String,
    pub pem: String,
    pub owner: Owner,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Owner {
    pub login: String,
}

/// Trades the temporary code GitHub sends on the way back for the credentials of the new app. It
/// works only once, and only within an hour.
pub async fn convert_manifest(api_url: &str, code: &str) -> Result<AppCredentials, Error> {
    let client = Client::new(GITHUB, api_url, "", Options::default()); // this endpoint takes no authentication
    let creds: AppCredentials = client.json(Method::POST, &format!("/app-manifests/{}/conversions", segment(code)?), None).await?;
    if creds.id == 0 || creds.pem.is_empty() {
        return Err(Error::Other("GitHub did not return the credentials of the app".into()));
    }
    Ok(creds)
}

/// Acts as the GitHub App, authenticated with a JWT signed with its private key. Never `Debug`.
pub struct App {
    api_url: String,
    id: i64,
    key: RsaKeyPair,
}

/// An account or organization where the app was installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installation {
    pub id: i64,
    pub account: String,
    /// `User` or `Organization`.
    pub account_type: String,
    /// The page for changing which repositories the app can see.
    pub html_url: String,
}

impl App {
    /// `pem` is the app's private key, PKCS#1 (what GitHub gives) or PKCS#8.
    pub fn new(api_url: &str, id: i64, pem: &[u8]) -> Result<App, Error> {
        let invalid = || Error::Other("invalid GitHub App private key".into());
        let key = match PrivateKeyDer::from_pem_slice(pem).map_err(|_| invalid())? {
            PrivateKeyDer::Pkcs1(der) => RsaKeyPair::from_der(der.secret_pkcs1_der()),
            PrivateKeyDer::Pkcs8(der) => RsaKeyPair::from_pkcs8(der.secret_pkcs8_der()),
            _ => return Err(Error::Other("the GitHub App private key is not RSA".into())),
        };
        Ok(App { api_url: api_url.into(), id, key: key.map_err(|_| invalid())? })
    }

    /// The token the app identifies itself to GitHub with. It lasts 9 minutes (10 is the maximum)
    /// and is dated a minute in the past to tolerate small clock differences.
    pub fn jwt(&self, now: DateTime<Utc>) -> Result<String, Error> {
        let claims = json!({
            "iat": (now - TimeDelta::minutes(1)).timestamp(),
            "exp": (now + TimeDelta::minutes(9)).timestamp(),
            "iss": self.id.to_string(),
        });
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let mut sig = vec![0; self.key.public().modulus_len()];
        self.key
            .sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), input.as_bytes(), &mut sig)
            .map_err(|_| Error::Other("cannot sign with the GitHub App private key".into()))?;
        Ok(format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig)))
    }

    fn client(&self) -> Result<Client, Error> {
        Ok(Client::new(GITHUB, &self.api_url, &self.jwt(Utc::now())?, Options::default()))
    }

    pub async fn installation(&self, id: i64) -> Result<Installation, Error> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Raw {
            id: i64,
            account: Account,
            html_url: String,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Account {
            login: String,
            r#type: String,
        }
        let raw: Raw = self.client()?.json(Method::GET, &format!("/app/installations/{id}"), None).await?;
        Ok(Installation { id: raw.id, account: raw.account.login, account_type: raw.account.r#type, html_url: raw.html_url })
    }

    /// Creates a one-hour token with access only to the repositories of that installation, and
    /// returns it with its expiry.
    pub async fn installation_token(&self, id: i64) -> Result<(String, DateTime<Utc>), Error> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Raw {
            token: String,
            expires_at: String,
        }
        let raw: Raw = self.client()?.json(Method::POST, &format!("/app/installations/{id}/access_tokens"), None).await?;
        let expires = DateTime::parse_from_rfc3339(&raw.expires_at)
            .map_err(|_| Error::Other("GitHub did not return the expiry of the token".into()))?;
        Ok((raw.token, expires.to_utc()))
    }

    /// Points the app's webhook at `url`, with a new secret.
    pub async fn update_webhook(&self, url: &str, secret: &str) -> Result<(), Error> {
        let body = json!({"url": url, "content_type": "json", "secret": secret, "insecure_ssl": "0"});
        self.client()?.run(Method::PATCH, "/app/hook/config", Some(&body)).await
    }
}
