//! Certificates (Go's `certificates.go` and `certs.go`): the DNS provider catalog, the DNS
//! providers used for DNS-01, custom certificates and the certificate status of every SSL domain.
//! Every change is applied live: the ACME manager picks up new credentials on its next pass.

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::domains::{INVALID_DOMAIN, normalize_domains};
use super::errors::{ApiError, internal};
use super::users::path_id;
use super::{AppState, JsonBody};
use crate::proxy::certs::{AcmeJson, CertStatus, check_key_pair, parse_cert_pem};
use crate::store::go_time::GoTime;
use crate::store::{Certificate, DnsProvider};

/// What the panel shows instead of a stored credential; sent back, it keeps the stored value.
pub const SECRET_MASK: &str = "••••••••";

#[derive(Serialize)]
pub struct DnsField {
    env: &'static str,
    label: &'static str,
    secret: bool,
    optional: bool,
}

#[derive(Serialize)]
pub struct DnsProviderInfo {
    code: &'static str,
    name: &'static str,
    fields: Vec<DnsField>,
    help: &'static str,
}

const fn field(env: &'static str, label: &'static str) -> DnsField {
    DnsField { env, label, secret: false, optional: false }
}

const fn secret(env: &'static str, label: &'static str) -> DnsField {
    DnsField { env, label, secret: true, optional: false }
}

const fn optional(env: &'static str, label: &'static str) -> DnsField {
    DnsField { env, label, secret: false, optional: true }
}

fn info(code: &'static str, name: &'static str, help: &'static str, fields: Vec<DnsField>) -> DnsProviderInfo {
    DnsProviderInfo { code, name, fields, help }
}

/// lego's most common providers; Go verified the variable names against Traefik v3.7.
static CATALOG: LazyLock<Vec<DnsProviderInfo>> = LazyLock::new(|| {
    vec![
        info("cloudflare", "Cloudflare", "Create an API token with the Zone → DNS → Edit permission for the zone.",
            vec![secret("CLOUDFLARE_DNS_API_TOKEN", "API token")]),
        info("route53", "Amazon Route 53", "An IAM user with permissions on route53:ChangeResourceRecordSets for the zone.",
            vec![field("AWS_ACCESS_KEY_ID", "Access key ID"), secret("AWS_SECRET_ACCESS_KEY", "Secret access key"),
                optional("AWS_REGION", "Region"), optional("AWS_HOSTED_ZONE_ID", "Hosted zone ID")]),
        info("digitalocean", "DigitalOcean", "A personal token with write permission.", vec![secret("DO_AUTH_TOKEN", "Token")]),
        info("ovh", "OVH", "Create the keys at api.ovh.com/createToken with access to /domain/zone.",
            vec![field("OVH_ENDPOINT", "Endpoint (ovh-eu, ovh-ca…)"), field("OVH_APPLICATION_KEY", "Application key"),
                secret("OVH_APPLICATION_SECRET", "Application secret"), secret("OVH_CONSUMER_KEY", "Consumer key")]),
        info("gandiv5", "Gandi", "", vec![secret("GANDIV5_PERSONAL_ACCESS_TOKEN", "Personal access token")]),
        info("godaddy", "GoDaddy", "", vec![field("GODADDY_API_KEY", "API key"), secret("GODADDY_API_SECRET", "API secret")]),
        info("namecheap", "Namecheap", "Enable API access and add the server's IP to the allowlist.",
            vec![field("NAMECHEAP_API_USER", "User"), secret("NAMECHEAP_API_KEY", "API key")]),
        info("porkbun", "Porkbun", "", vec![field("PORKBUN_API_KEY", "API key"), secret("PORKBUN_SECRET_API_KEY", "Secret API key")]),
        info("duckdns", "Duck DNS", "", vec![secret("DUCKDNS_TOKEN", "Token")]),
    ]
});

static PROVIDER_CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9.-]{1,30}$").expect("valid regex"));
static ENV_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9_]{1,63}$").expect("valid regex"));

/// Names that match the pattern but would alter library loading or network egress.
const ENV_DENIED: [&str; 8] =
    ["LD_PRELOAD", "LD_LIBRARY_PATH", "LD_AUDIT", "PATH", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"];

const fn bad(code: &'static str, message: &'static str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, code, message)
}

const PROVIDER_CODE_INVALID: ApiError = bad("dns_provider_code_invalid", "Invalid provider code (e.g. cloudflare, hetznerv2…)");
const ZONE_INVALID: ApiError = bad("dns_zone_invalid", "Zones: invalid domain: {domain}");
const NO_ZONES: ApiError = bad("dns_no_zones", "Zones: enter at least one domain");
const ZONE_WILDCARD: ApiError = bad("dns_zone_wildcard", "Zones are domains without a wildcard (e.g. example.com)");
const ENV_NAME_INVALID: ApiError = bad("dns_env_name_invalid", "Invalid variable name: \"{name}\"");
const FIELD_MISSING: ApiError = bad("dns_field_missing", "{field} is missing");
const ENV_REQUIRED: ApiError =
    bad("dns_env_required", "Enter the provider's environment variables (see the lego documentation)");
const ZONE_TAKEN: ApiError =
    ApiError::new(StatusCode::CONFLICT, "dns_zone_taken", "The zone {zone} is already managed by {provider}");
const PROVIDER_NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "dns_provider_not_found", "Provider not found");
const KEY_PAIR_INVALID: ApiError =
    bad("cert_key_pair_invalid", "The certificate and key are invalid or don't match: {detail}");
const NO_DOMAINS: ApiError = bad("cert_no_domains", "The certificate doesn't name any domain");
const CERT_NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "cert_not_found", "Certificate not found");

/// `GET /api/dns-providers/catalog`.
pub async fn catalog() -> Json<&'static [DnsProviderInfo]> {
    Json(CATALOG.as_slice())
}

/// A provider's opened environment variables (empty if they can't be read).
fn open_env(st: &AppState, p: &DnsProvider) -> BTreeMap<String, String> {
    st.secrets.open(&p.env_enc).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default()
}

/// `GET /api/dns-providers`: every value masked, since any of them may be a credential.
pub async fn list_dns_providers(State(st): State<AppState>) -> Result<Json<Vec<Value>>, ApiError> {
    let list = st.store.list_dns_providers().await.map_err(internal)?;
    let out = list
        .iter()
        .map(|p| {
            let mut v = serde_json::to_value(p).expect("provider serializes");
            v["env"] = json!(open_env(&st, p).into_keys().map(|k| (k, SECRET_MASK)).collect::<BTreeMap<_, _>>());
            v
        })
        .collect();
    Ok(Json(out))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct DnsProviderInput {
    provider: String,
    zones: Vec<String>,
    /// A masked value keeps the stored one.
    env: BTreeMap<String, String>,
}

impl DnsProviderInput {
    fn build(&self, previous: &BTreeMap<String, String>) -> Result<(DnsProvider, BTreeMap<String, String>), ApiError> {
        let code = self.provider.trim().to_lowercase();
        if !PROVIDER_CODE.is_match(&code) {
            return Err(PROVIDER_CODE_INVALID);
        }
        let zones = normalize_domains(&self.zones).map_err(|e| match e.code == INVALID_DOMAIN.code {
            true => ZONE_INVALID.with("domain", e.params["domain"].as_str().unwrap_or_default()),
            false => NO_ZONES,
        })?;
        if zones.iter().any(|z| z.starts_with("*.")) {
            return Err(ZONE_WILDCARD);
        }
        let mut env = BTreeMap::new();
        for (k, v) in &self.env {
            let k = k.trim();
            if !ENV_KEY.is_match(k) || ENV_DENIED.contains(&k) {
                return Err(ENV_NAME_INVALID.with("name", k));
            }
            let v = if v == SECRET_MASK { previous.get(k).map_or("", String::as_str) } else { v.as_str() };
            let v = v.trim();
            if !v.is_empty() {
                env.insert(k.to_string(), v.to_string());
            }
        }
        if let Some(info) = CATALOG.iter().find(|p| p.code == code) {
            if let Some(f) = info.fields.iter().find(|f| !f.optional && !env.contains_key(f.env)) {
                return Err(FIELD_MISSING.with("field", f.label).with("env", f.env));
            }
        } else if env.is_empty() {
            return Err(ENV_REQUIRED);
        }
        Ok((DnsProvider { provider: code, zones, ..Default::default() }, env))
    }
}

/// `PUT /api/dns-providers`: creates the provider or updates the one with the same code.
pub async fn save_dns_provider(
    State(st): State<AppState>,
    JsonBody(input): JsonBody<DnsProviderInput>,
) -> Result<Json<Value>, ApiError> {
    let list = st.store.list_dns_providers().await.map_err(internal)?;
    let code = input.provider.trim().to_lowercase();
    let existing = list.iter().rfind(|p| p.provider == code);
    let previous = existing.map(|p| open_env(&st, p)).unwrap_or_default();
    let (mut p, env) = input.build(&previous)?;
    // A zone can only have one provider.
    for other in list.iter().filter(|o| o.provider != p.provider) {
        if let Some(z) = p.zones.iter().find(|z| other.zones.contains(z)) {
            return Err(ZONE_TAKEN.with("zone", z).with("provider", &other.provider));
        }
    }
    p.env_enc = st.secrets.seal(&serde_json::to_vec(&env).expect("env serializes"));
    match existing {
        Some(e) => {
            p.id = e.id;
            st.store.update_dns_provider(&p).await.map_err(internal)?;
        }
        None => st.store.create_dns_provider(&mut p).await.map_err(internal)?,
    }
    // Also refreshes the credentials `dns_env` hands to the ACME manager.
    st.apply().await.map_err(internal)?;
    Ok(Json(json!({"id": p.id, "traefik_restarted": false})))
}

/// `DELETE /api/dns-providers/{id}`.
pub async fn delete_dns_provider(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    match st.store.delete_dns_provider(path_id(&id)?).await {
        Ok(()) => {}
        Err(sea_orm::DbErr::RecordNotFound(_)) => return Err(PROVIDER_NOT_FOUND),
        Err(e) => return Err(internal(e)),
    }
    st.apply().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/custom-certificates` (never the PEM nor the key).
pub async fn list_custom(State(st): State<AppState>) -> Result<Json<Vec<Certificate>>, ApiError> {
    Ok(Json(st.store.list_certificates().await.map_err(internal)?))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct CustomCertInput {
    name: String,
    cert: String,
    key: String,
}

/// `POST /api/custom-certificates`: the key must match the certificate; it is stored sealed.
pub async fn upload_custom(
    State(st): State<AppState>,
    JsonBody(input): JsonBody<CustomCertInput>,
) -> Result<(StatusCode, Json<Certificate>), ApiError> {
    let leaf = check_key_pair(&input.cert, &input.key).map_err(|e| KEY_PAIR_INVALID.with("detail", e))?;
    let mut domains = leaf.dns_names;
    if domains.is_empty() && !leaf.subject_cn.is_empty() {
        domains = vec![leaf.subject_cn];
    }
    let Some(first) = domains.first() else { return Err(NO_DOMAINS) };
    let name = match input.name.trim() {
        "" => first.clone(),
        n => n.to_string(),
    };
    let mut c = Certificate {
        name,
        domains,
        issuer: leaf.issuer_cn,
        not_after: GoTime(leaf.info.not_after),
        cert_pem: input.cert,
        key_enc: st.secrets.seal(input.key.as_bytes()),
        ..Default::default()
    };
    st.store.create_certificate(&mut c).await.map_err(internal)?;
    st.apply().await.map_err(internal)?;
    Ok((StatusCode::CREATED, Json(c)))
}

/// `DELETE /api/custom-certificates/{id}`.
pub async fn delete_custom(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    match st.store.delete_certificate(path_id(&id)?).await {
        Ok(()) => {}
        Err(sea_orm::DbErr::RecordNotFound(_)) => return Err(CERT_NOT_FOUND),
        Err(e) => return Err(internal(e)),
    }
    st.apply().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/certificates`: the status of every domain with SSL turned on (enabled proxy
/// hosts and redirects, sites and apps).
pub async fn status(State(st): State<AppState>) -> Result<Json<Vec<CertStatus>>, ApiError> {
    Ok(Json(statuses(&st).await?))
}

/// The status of every domain with SSL turned on, now (the API and the expiry monitor).
pub async fn statuses(st: &AppState) -> Result<Vec<CertStatus>, ApiError> {
    let hosts = st.store.list_proxy_hosts().await.map_err(internal)?;
    let sites = st.store.list_sites().await.map_err(internal)?;
    let apps = st.store.list_apps().await.map_err(internal)?;
    let redirects = st.store.list_redirects().await.map_err(internal)?;
    let mut domains: Vec<String> = hosts
        .into_iter()
        .filter(|h| h.ssl && h.enabled)
        .flat_map(|h| h.domains)
        .chain(sites.into_iter().filter(|s| s.ssl).flat_map(|s| s.domains))
        .chain(apps.into_iter().filter(|a| a.ssl).flat_map(|a| a.domains))
        .chain(redirects.into_iter().filter(|r| r.ssl && r.enabled).flat_map(|r| r.domains))
        .collect();
    domains.sort();
    domains.dedup();

    let mut custom = HashMap::new();
    for c in st.store.list_certificates().await.map_err(internal)? {
        if let Some(p) = parse_cert_pem(&c.cert_pem) {
            custom.extend(c.domains.into_iter().map(|d| (d, p.info.clone())));
        }
    }
    let acme = AcmeJson::load(&st.acme_json_path()).map_err(internal)?.certificates();
    Ok(st.tracker.status(&acme, &domains, chrono::Utc::now(), &custom))
}
