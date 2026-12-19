//! Proxy hosts, redirect hosts, streams, access lists, DNS providers and certificates
//! (the Go `ProxyHost`, `RedirectHost`, `Stream`, `AccessList`, `DNSProvider` and
//! `Certificate` types and their queries). JSON text columns hold Go's compact
//! `json.Marshal` output, so field order here is Go's.

use sea_orm::{ActiveModelTrait, DbErr, EntityTrait, QueryOrder, Set, Unchanged};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::go_time::GoTime;
use super::{Store, access_list, certificate, dns_provider, proxy_host, redirect_host, stream};

/// Target types of a proxy host.
pub const TARGET_DOCKER: &str = "docker";
pub const TARGET_HOST: &str = "host";
pub const TARGET_EXTERNAL: &str = "external";

/// Access of a location: inherited from its host, open to all, or an access list.
pub const LOCATION_ACCESS_INHERIT: &str = "inherit";
pub const LOCATION_ACCESS_PUBLIC: &str = "public";
pub const LOCATION_ACCESS_LIST: &str = "list";

pub const SETTING_PREVIEW_DOMAIN: &str = "preview_domain";
pub const SETTING_PREVIEW_ACCESS_LIST: &str = "preview_access_list";

// Lets the structs below derive `Default` (go_time.rs is not this module's to edit).
#[allow(clippy::derivable_impls)]
impl Default for GoTime {
    fn default() -> Self {
        GoTime(Default::default())
    }
}

/// A custom location of a proxy host; it is also API input.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyLocation {
    pub path: String,
    pub target_type: String,
    pub forward_scheme: String,
    pub forward_host: String,
    pub forward_port: i64,
    /// Removes `path` before forwarding (`/api/users` -> `/users`).
    pub strip_prefix: bool,
    pub access: String,
    pub access_list_id: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxyHost {
    pub id: i64,
    pub domains: Vec<String>,
    pub target_type: String,
    pub forward_scheme: String,
    pub forward_host: String,
    pub forward_port: i64,
    pub ssl: bool,
    pub force_https: bool,
    pub hsts: bool,
    pub skip_tls_verify: bool,
    pub preserve_host: bool,
    pub enabled: bool,
    pub access_list_id: Option<i64>,
    pub locations: Vec<ProxyLocation>,
    pub created_at: GoTime,
    pub updated_at: GoTime,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RedirectHost {
    pub id: i64,
    pub domains: Vec<String>,
    pub target: String,
    /// 301; otherwise 302.
    pub permanent: bool,
    /// `old.com/x` -> `new.com/x`.
    pub preserve_path: bool,
    pub ssl: bool,
    pub enabled: bool,
    pub created_at: GoTime,
    pub updated_at: GoTime,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Stream {
    pub id: i64,
    pub protocol: String,
    pub listen_port: i64,
    pub forward_host: String,
    pub forward_port: i64,
    pub enabled: bool,
    pub created_at: GoTime,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AccessUser {
    pub username: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub password_hash: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AccessList {
    pub id: i64,
    pub name: String,
    pub users: Vec<AccessUser>,
    pub allow_ips: Vec<String>,
    pub created_at: GoTime,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DnsProvider {
    pub id: i64,
    /// lego's provider code: cloudflare, route53...
    pub provider: String,
    pub zones: Vec<String>,
    /// The provider's environment variables, sealed with `SecretBox`.
    #[serde(skip)]
    pub env_enc: Vec<u8>,
    pub created_at: GoTime,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Certificate {
    pub id: i64,
    pub name: String,
    pub domains: Vec<String>,
    pub issuer: String,
    pub not_after: GoTime,
    #[serde(skip)]
    pub cert_pem: String,
    #[serde(skip)]
    pub key_enc: Vec<u8>,
    pub created_at: GoTime,
}

fn enc<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).expect("plain structs serialize")
}

/// A `null` column reads as an empty list, like Go's `json.Unmarshal`.
fn dec<T: DeserializeOwned>(s: &str) -> Result<Vec<T>, DbErr> {
    serde_json::from_str::<Option<Vec<T>>>(s).map(Option::unwrap_or_default).map_err(|e| DbErr::Json(e.to_string()))
}

fn must_affect(rows: u64, what: &str, id: i64) -> Result<(), DbErr> {
    if rows == 0 { Err(DbErr::RecordNotFound(format!("{what} {id}"))) } else { Ok(()) }
}

/// An update that matched no row is "not found".
fn updated<T>(r: Result<T, DbErr>, what: &str, id: i64) -> Result<(), DbErr> {
    match r {
        Ok(_) => Ok(()),
        Err(DbErr::RecordNotUpdated) => Err(DbErr::RecordNotFound(format!("{what} {id}"))),
        Err(e) => Err(e),
    }
}

impl TryFrom<proxy_host::Model> for ProxyHost {
    type Error = DbErr;
    fn try_from(m: proxy_host::Model) -> Result<Self, DbErr> {
        Ok(ProxyHost {
            id: m.id,
            domains: dec(&m.domains)?,
            target_type: m.target_type,
            forward_scheme: m.forward_scheme,
            forward_host: m.forward_host,
            forward_port: m.forward_port,
            ssl: m.ssl,
            force_https: m.force_https,
            hsts: m.hsts,
            skip_tls_verify: m.skip_tls_verify,
            preserve_host: m.preserve_host,
            enabled: m.enabled,
            access_list_id: m.access_list_id,
            locations: dec(&m.locations)?,
            created_at: m.created_at,
            updated_at: m.updated_at,
        })
    }
}

impl TryFrom<redirect_host::Model> for RedirectHost {
    type Error = DbErr;
    fn try_from(m: redirect_host::Model) -> Result<Self, DbErr> {
        Ok(RedirectHost {
            id: m.id,
            domains: dec(&m.domains)?,
            target: m.target,
            permanent: m.permanent,
            preserve_path: m.preserve_path,
            ssl: m.ssl,
            enabled: m.enabled,
            created_at: m.created_at,
            updated_at: m.updated_at,
        })
    }
}

impl From<stream::Model> for Stream {
    fn from(m: stream::Model) -> Self {
        Stream {
            id: m.id,
            protocol: m.protocol,
            listen_port: m.listen_port,
            forward_host: m.forward_host,
            forward_port: m.forward_port,
            enabled: m.enabled,
            created_at: m.created_at,
        }
    }
}

impl TryFrom<access_list::Model> for AccessList {
    type Error = DbErr;
    fn try_from(m: access_list::Model) -> Result<Self, DbErr> {
        Ok(AccessList { id: m.id, name: m.name, users: dec(&m.users)?, allow_ips: dec(&m.allow_ips)?, created_at: m.created_at })
    }
}

impl TryFrom<dns_provider::Model> for DnsProvider {
    type Error = DbErr;
    fn try_from(m: dns_provider::Model) -> Result<Self, DbErr> {
        Ok(DnsProvider { id: m.id, provider: m.provider, zones: dec(&m.zones)?, env_enc: m.env_enc, created_at: m.created_at })
    }
}

impl TryFrom<certificate::Model> for Certificate {
    type Error = DbErr;
    fn try_from(m: certificate::Model) -> Result<Self, DbErr> {
        Ok(Certificate {
            id: m.id,
            name: m.name,
            domains: dec(&m.domains)?,
            issuer: m.issuer,
            not_after: m.not_after,
            cert_pem: m.cert_pem,
            key_enc: m.key_enc,
            created_at: m.created_at,
        })
    }
}

fn proxy_host_active(h: &ProxyHost) -> proxy_host::ActiveModel {
    proxy_host::ActiveModel {
        domains: Set(enc(&h.domains)),
        target_type: Set(h.target_type.clone()),
        forward_scheme: Set(h.forward_scheme.clone()),
        forward_host: Set(h.forward_host.clone()),
        forward_port: Set(h.forward_port),
        ssl: Set(h.ssl),
        force_https: Set(h.force_https),
        hsts: Set(h.hsts),
        skip_tls_verify: Set(h.skip_tls_verify),
        preserve_host: Set(h.preserve_host),
        enabled: Set(h.enabled),
        access_list_id: Set(h.access_list_id),
        locations: Set(enc(&h.locations)),
        updated_at: Set(h.updated_at),
        ..Default::default()
    }
}

fn redirect_active(r: &RedirectHost) -> redirect_host::ActiveModel {
    redirect_host::ActiveModel {
        domains: Set(enc(&r.domains)),
        target: Set(r.target.clone()),
        permanent: Set(r.permanent),
        preserve_path: Set(r.preserve_path),
        ssl: Set(r.ssl),
        enabled: Set(r.enabled),
        updated_at: Set(r.updated_at),
        ..Default::default()
    }
}

impl Store {
    pub async fn list_proxy_hosts(&self) -> Result<Vec<ProxyHost>, DbErr> {
        let rows = proxy_host::Entity::find().order_by_asc(proxy_host::Column::Id).all(&self.db).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    pub async fn get_proxy_host(&self, id: i64) -> Result<Option<ProxyHost>, DbErr> {
        proxy_host::Entity::find_by_id(id).one(&self.db).await?.map(TryInto::try_into).transpose()
    }

    /// Sets `id`, `created_at` and `updated_at`.
    pub async fn create_proxy_host(&self, h: &mut ProxyHost) -> Result<(), DbErr> {
        h.created_at = GoTime::now();
        h.updated_at = h.created_at;
        let mut a = proxy_host_active(h);
        a.created_at = Set(h.created_at);
        h.id = a.insert(&self.db).await?.id;
        Ok(())
    }

    /// Rewrites every editable column and sets `updated_at`; `created_at` is kept.
    pub async fn update_proxy_host(&self, h: &mut ProxyHost) -> Result<(), DbErr> {
        h.updated_at = GoTime::now();
        let mut a = proxy_host_active(h);
        a.id = Unchanged(h.id);
        updated(a.update(&self.db).await, "proxy host", h.id)
    }

    pub async fn delete_proxy_host(&self, id: i64) -> Result<(), DbErr> {
        must_affect(proxy_host::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "proxy host", id)
    }

    pub async fn list_redirects(&self) -> Result<Vec<RedirectHost>, DbErr> {
        let rows = redirect_host::Entity::find().order_by_asc(redirect_host::Column::Id).all(&self.db).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    pub async fn get_redirect(&self, id: i64) -> Result<Option<RedirectHost>, DbErr> {
        redirect_host::Entity::find_by_id(id).one(&self.db).await?.map(TryInto::try_into).transpose()
    }

    pub async fn create_redirect(&self, r: &mut RedirectHost) -> Result<(), DbErr> {
        r.created_at = GoTime::now();
        r.updated_at = r.created_at;
        let mut a = redirect_active(r);
        a.created_at = Set(r.created_at);
        r.id = a.insert(&self.db).await?.id;
        Ok(())
    }

    pub async fn update_redirect(&self, r: &mut RedirectHost) -> Result<(), DbErr> {
        r.updated_at = GoTime::now();
        let mut a = redirect_active(r);
        a.id = Unchanged(r.id);
        updated(a.update(&self.db).await, "redirect host", r.id)
    }

    pub async fn delete_redirect(&self, id: i64) -> Result<(), DbErr> {
        must_affect(redirect_host::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "redirect host", id)
    }

    /// Ordered by listen port.
    pub async fn list_streams(&self) -> Result<Vec<Stream>, DbErr> {
        let rows = stream::Entity::find()
            .order_by_asc(stream::Column::ListenPort)
            .order_by_asc(stream::Column::Id)
            .all(&self.db)
            .await?;
        Ok(rows.into_iter().map(Stream::from).collect())
    }

    pub async fn get_stream(&self, id: i64) -> Result<Option<Stream>, DbErr> {
        Ok(stream::Entity::find_by_id(id).one(&self.db).await?.map(Stream::from))
    }

    pub async fn create_stream(&self, s: &mut Stream) -> Result<(), DbErr> {
        s.created_at = GoTime::now();
        let a = stream::ActiveModel {
            protocol: Set(s.protocol.clone()),
            listen_port: Set(s.listen_port),
            forward_host: Set(s.forward_host.clone()),
            forward_port: Set(s.forward_port),
            enabled: Set(s.enabled),
            created_at: Set(s.created_at),
            ..Default::default()
        };
        s.id = a.insert(&self.db).await?.id;
        Ok(())
    }

    /// Rewrites every editable column (there is no `updated_at`).
    pub async fn update_stream(&self, s: &Stream) -> Result<(), DbErr> {
        let a = stream::ActiveModel {
            id: Unchanged(s.id),
            protocol: Set(s.protocol.clone()),
            listen_port: Set(s.listen_port),
            forward_host: Set(s.forward_host.clone()),
            forward_port: Set(s.forward_port),
            enabled: Set(s.enabled),
            ..Default::default()
        };
        updated(a.update(&self.db).await, "stream", s.id)
    }

    pub async fn delete_stream(&self, id: i64) -> Result<(), DbErr> {
        must_affect(stream::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "stream", id)
    }

    pub async fn list_access_lists(&self) -> Result<Vec<AccessList>, DbErr> {
        let rows = access_list::Entity::find().order_by_asc(access_list::Column::Id).all(&self.db).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    pub async fn get_access_list(&self, id: i64) -> Result<Option<AccessList>, DbErr> {
        access_list::Entity::find_by_id(id).one(&self.db).await?.map(TryInto::try_into).transpose()
    }

    pub async fn create_access_list(&self, l: &mut AccessList) -> Result<(), DbErr> {
        l.created_at = GoTime::now();
        let a = access_list::ActiveModel {
            name: Set(l.name.clone()),
            users: Set(enc(&l.users)),
            allow_ips: Set(enc(&l.allow_ips)),
            created_at: Set(l.created_at),
            ..Default::default()
        };
        l.id = a.insert(&self.db).await?.id;
        Ok(())
    }

    /// Writes only `name`, `users` and `allow_ips`.
    pub async fn update_access_list(&self, l: &AccessList) -> Result<(), DbErr> {
        let a = access_list::ActiveModel {
            id: Unchanged(l.id),
            name: Set(l.name.clone()),
            users: Set(enc(&l.users)),
            allow_ips: Set(enc(&l.allow_ips)),
            ..Default::default()
        };
        updated(a.update(&self.db).await, "access list", l.id)
    }

    pub async fn delete_access_list(&self, id: i64) -> Result<(), DbErr> {
        must_affect(access_list::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "access list", id)
    }

    pub async fn list_dns_providers(&self) -> Result<Vec<DnsProvider>, DbErr> {
        let rows = dns_provider::Entity::find().order_by_asc(dns_provider::Column::Id).all(&self.db).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    pub async fn create_dns_provider(&self, p: &mut DnsProvider) -> Result<(), DbErr> {
        p.created_at = GoTime::now();
        let a = dns_provider::ActiveModel {
            provider: Set(p.provider.clone()),
            zones: Set(enc(&p.zones)),
            env_enc: Set(p.env_enc.clone()),
            created_at: Set(p.created_at),
            ..Default::default()
        };
        p.id = a.insert(&self.db).await?.id;
        Ok(())
    }

    /// Writes only `zones` and `env_enc`.
    pub async fn update_dns_provider(&self, p: &DnsProvider) -> Result<(), DbErr> {
        let a = dns_provider::ActiveModel {
            id: Unchanged(p.id),
            zones: Set(enc(&p.zones)),
            env_enc: Set(p.env_enc.clone()),
            ..Default::default()
        };
        updated(a.update(&self.db).await, "DNS provider", p.id)
    }

    pub async fn delete_dns_provider(&self, id: i64) -> Result<(), DbErr> {
        must_affect(dns_provider::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "DNS provider", id)
    }

    pub async fn list_certificates(&self) -> Result<Vec<Certificate>, DbErr> {
        let rows = certificate::Entity::find().order_by_asc(certificate::Column::Id).all(&self.db).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    pub async fn create_certificate(&self, c: &mut Certificate) -> Result<(), DbErr> {
        c.created_at = GoTime::now();
        let a = certificate::ActiveModel {
            name: Set(c.name.clone()),
            domains: Set(enc(&c.domains)),
            issuer: Set(c.issuer.clone()),
            not_after: Set(c.not_after),
            cert_pem: Set(c.cert_pem.clone()),
            key_enc: Set(c.key_enc.clone()),
            created_at: Set(c.created_at),
            ..Default::default()
        };
        c.id = a.insert(&self.db).await?.id;
        Ok(())
    }

    pub async fn delete_certificate(&self, id: i64) -> Result<(), DbErr> {
        must_affect(certificate::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "certificate", id)
    }
}
