#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

use reqwest::{StatusCode, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{net::Ipv4Addr, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    time::{sleep, timeout},
};
use url::{Host, Url};
use uuid::Uuid;

mod terminal;
pub use terminal::NekoTerminalLease;
mod web;
pub use web::WebEnrollment;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("expected an HTTPS hub URL or loopback HTTP URL")]
    InvalidHub,
    #[error("invalid device credentials or registration")]
    InvalidDevice,
    #[error("invalid or expired Neko Terminal service lease")]
    InvalidLease,
    #[error("invalid device enrollment challenge")]
    InvalidEnrollment,
    #[error("device enrollment was denied")]
    EnrollmentDenied,
    #[error("device enrollment has expired or was already claimed")]
    EnrollmentExpired,
    #[error("MingHub returned HTTP {0}")]
    Http(StatusCode),
    #[error("MingHub request failed")]
    Request(#[from] reqwest::Error),
    #[error("ming-cli I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("unexpected ming-cli response; check SDK protocol support")]
    Protocol,
    #[error("TUN privileges required")]
    Permission,
    #[error("tunnel failed")]
    Fault,
    #[error("multiple devices match the requested Magic DNS name")]
    AmbiguousName,
    #[error("timed out waiting for ming-cli")]
    Timeout,
}

fn hub_url(base: &str) -> Result<Url, Error> {
    let mut url = Url::parse(base).map_err(|_| Error::InvalidHub)?;
    let local = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain("localhost")) => true,
        _ => false,
    };
    if !(url.scheme() == "https" || url.scheme() == "http" && local)
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::InvalidHub);
    }
    url.path_segments_mut()
        .map_err(|_| Error::InvalidHub)?
        .pop_if_empty()
        .extend(["api", "sdk", "v1", "tunnels"]);
    Ok(url)
}

fn http() -> Result<reqwest::Client, Error> {
    Ok(reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(20))
        .build()?)
}

async fn send<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T, Error> {
    let response = request.send().await?;
    if !response.status().is_success() {
        return Err(Error::Http(response.status()));
    }
    Ok(response.json().await?)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct Network {
    pub id: i32,
    pub name: String,
}

pub struct Client {
    http: reqwest::Client,
    base: String,
    key: String,
}

impl Client {
    pub fn new(base: &str, key: impl Into<String>) -> Result<Self, Error> {
        hub_url(base)?;
        Ok(Self {
            http: http()?,
            base: base.into(),
            key: key.into(),
        })
    }

    /// Lists only networks that accept enrollments with this key (MingHub 0.3.51+).
    pub async fn list_networks(&self) -> Result<Vec<Network>, Error> {
        let url = hub_url(&self.base)?
            .join("networks")
            .map_err(|_| Error::InvalidHub)?;
        send(self.http.get(url).bearer_auth(&self.key)).await
    }

    /// Enrolls with a key scoped to exactly one available network.
    pub async fn create_tunnel(&self, name: &str) -> Result<Tunnel, Error> {
        self.enroll(None, name).await
    }

    /// Enrolls in a network returned by `list_networks` (MingHub 0.3.51+).
    pub async fn create_tunnel_in(&self, network: i32, name: &str) -> Result<Tunnel, Error> {
        self.enroll(Some(network), name).await
    }

    async fn enroll(&self, network: Option<i32>, name: &str) -> Result<Tunnel, Error> {
        let mut body = serde_json::json!({"name":name});
        if let Some(id) = network {
            body["network"] = id.into();
        }
        let device: Device = send(
            self.http
                .post(hub_url(&self.base)?)
                .bearer_auth(&self.key)
                .json(&body),
        )
        .await?;
        if network.is_some_and(|id| id != device.network) {
            return Err(Error::InvalidDevice);
        }
        Tunnel::from_parts(
            self.http.clone(),
            Credentials {
                base: self.base.clone(),
                device,
            },
        )
    }
}

#[derive(Serialize, Deserialize)]
struct Credentials {
    base: String,
    device: Device,
}

#[derive(Serialize, Deserialize)]
struct Device {
    id: Uuid,
    machine: Uuid,
    network: i32,
    name: String,
    endpoint: String,
    token: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Approval {
    Pending,
    Approved,
    Revoked,
    Deleted,
    Paused,
}

#[derive(Debug, Deserialize)]
pub struct DeviceStatus {
    pub status: Approval,
    pub ipv4: Option<Ipv4Addr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MagicDnsMode {
    Inherit,
    Enabled,
    Disabled,
}

#[derive(Debug, Deserialize)]
pub struct MagicDns {
    pub mode: MagicDnsMode,
    pub enabled: bool,
    pub hostname: String,
    pub domain: String,
    pub name: Option<String>,
}

pub struct Tunnel {
    http: reqwest::Client,
    credentials: Credentials,
}

impl Tunnel {
    fn from_parts(http: reqwest::Client, credentials: Credentials) -> Result<Self, Error> {
        hub_url(&credentials.base)?;
        let device = &credentials.device;
        let endpoint = Url::parse(&device.endpoint).map_err(|_| Error::InvalidDevice)?;
        if endpoint.scheme() != "tcp"
            || endpoint.host().is_none()
            || endpoint.port().unwrap_or(0) == 0
            || !endpoint.path().is_empty()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || !device.token.starts_with("tmp_")
            || device.token.len() > 128
            || !device
                .token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(Error::InvalidDevice);
        }
        Ok(Self { http, credentials })
    }

    pub fn id(&self) -> Uuid {
        self.credentials.device.id
    }
    pub fn network(&self) -> i32 {
        self.credentials.device.network
    }
    pub fn name(&self) -> &str {
        &self.credentials.device.name
    }
    pub fn export(&self) -> Result<String, Error> {
        serde_json::to_string(&self.credentials).map_err(|_| Error::InvalidDevice)
    }
    pub fn restore(secret: &str) -> Result<Self, Error> {
        Self::from_parts(
            http()?,
            serde_json::from_str(secret).map_err(|_| Error::InvalidDevice)?,
        )
    }

    fn device_url(&self) -> Result<Url, Error> {
        let mut url = hub_url(&self.credentials.base)?;
        url.path_segments_mut()
            .map_err(|_| Error::InvalidHub)?
            .push(&self.id().to_string());
        Ok(url)
    }

    pub async fn status(&self) -> Result<DeviceStatus, Error> {
        send(
            self.http
                .get(self.device_url()?)
                .bearer_auth(&self.credentials.device.token),
        )
        .await
    }

    async fn dns_request(&self, change: Option<serde_json::Value>) -> Result<MagicDns, Error> {
        let mut url = self.device_url()?;
        url.path_segments_mut()
            .map_err(|_| Error::InvalidHub)?
            .push("magic-dns");
        let request = match change {
            Some(body) => self.http.patch(url).json(&body),
            None => self.http.get(url),
        };
        send(request.bearer_auth(&self.credentials.device.token)).await
    }

    pub async fn magic_dns(&self) -> Result<MagicDns, Error> {
        self.dns_request(None).await
    }

    pub async fn set_magic_dns(&self, mode: MagicDnsMode) -> Result<MagicDns, Error> {
        self.dns_request(Some(serde_json::json!({"action":"set_mode", "mode":mode})))
            .await
    }

    pub async fn set_magic_dns_hostname(&self, hostname: Option<&str>) -> Result<MagicDns, Error> {
        let body = match hostname {
            Some(label) => serde_json::json!({"action":"set_hostname", "hostname":label}),
            None => serde_json::json!({"action":"reset_hostname"}),
        };
        self.dns_request(Some(body)).await
    }

    pub async fn connect(&self, executable: impl AsRef<Path>) -> Result<Connection, Error> {
        let mut child = Command::new(executable.as_ref())
            .arg("sdk")
            .env_remove("MING_API_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let output = BufReader::new(child.stdout.take().ok_or(Error::Protocol)?).lines();
        let mut connection = Connection {
            child,
            output,
            id: self.id(),
        };
        let device = &self.credentials.device;
        timeout(Duration::from_secs(20), async {
            if connection.line().await? != "ming-sdk/1" { return Err(Error::Protocol); }
            let setup = serde_json::json!({"input":format!("{}/{}",device.endpoint,device.token),"machine":device.machine,"name":device.name});
            connection.exchange(&setup.to_string()).await
        }).await.map_err(|_|Error::Timeout)??;
        Ok(connection)
    }
}

#[derive(Debug, Deserialize)]
pub struct Peer {
    pub host: String,
    pub ip: Option<String>,
    pub direct: bool,
}

#[derive(Debug, Deserialize)]
pub struct Interface {
    pub id: Uuid,
    pub running: bool,
    pub ip: Option<String>,
    pub rx: u64,
    pub tx: u64,
    pub routes: Vec<Peer>,
    #[serde(rename = "magicDnsName", alias = "magic_dns_name")]
    pub magic_dns_name: Option<String>,
    #[serde(rename = "magicDnsDomain", alias = "magic_dns_domain")]
    pub magic_dns_domain: Option<String>,
}

impl Interface {
    pub fn resolve_magic_dns(&self, name: &str) -> Result<Option<Ipv4Addr>, Error> {
        let Some(domain) = self
            .magic_dns_domain
            .as_deref()
            .filter(|domain| !domain.is_empty() && self.running)
        else {
            return Ok(None);
        };
        let name = name.strip_suffix('.').unwrap_or(name);
        let mut addresses = std::collections::BTreeSet::new();
        let mut add = |candidate: &str, ip: Option<&str>| {
            if name.eq_ignore_ascii_case(candidate)
                && let Some(address) =
                    ip.and_then(|value| value.split('/').next()?.parse::<Ipv4Addr>().ok())
            {
                addresses.insert(address);
            }
        };
        if let Some(own) = &self.magic_dns_name {
            add(own, self.ip.as_deref());
        }
        for peer in &self.routes {
            if !peer.host.is_empty() {
                add(&format!("{}.{domain}", peer.host), peer.ip.as_deref());
            }
        }
        if addresses.len() > 1 {
            return Err(Error::AmbiguousName);
        }
        Ok(addresses.pop_first())
    }
}

#[derive(Debug, Deserialize)]
pub struct Snapshot {
    pub state: String,
    #[serde(default)]
    pub rows: Vec<Interface>,
}

pub struct Connection {
    child: Child,
    output: Lines<BufReader<ChildStdout>>,
    id: Uuid,
}

impl Connection {
    async fn line(&mut self) -> Result<String, Error> {
        self.output.next_line().await?.ok_or(Error::Protocol)
    }

    async fn exchange(&mut self, payload: &str) -> Result<Snapshot, Error> {
        self.child
            .stdin
            .as_mut()
            .ok_or(Error::Protocol)?
            .write_all(format!("{payload}\n").as_bytes())
            .await?;
        let snapshot: Snapshot =
            serde_json::from_str(&self.line().await?).map_err(|_| Error::Protocol)?;
        match snapshot.state.as_str() {
            "tunRequired" => Err(Error::Permission),
            "fault" => Err(Error::Fault),
            _ => Ok(snapshot),
        }
    }

    pub async fn status(&mut self) -> Result<Snapshot, Error> {
        self.exchange("null").await
    }

    pub async fn interface(&mut self) -> Result<Option<Interface>, Error> {
        Ok(self
            .status()
            .await?
            .rows
            .into_iter()
            .find(|row| row.id == self.id))
    }

    pub async fn resolve_magic_dns(&mut self, name: &str) -> Result<Option<Ipv4Addr>, Error> {
        match self.interface().await? {
            Some(interface) => interface.resolve_magic_dns(name),
            None => Ok(None),
        }
    }

    pub async fn wait_for_ip(&mut self, limit: Duration) -> Result<Ipv4Addr, Error> {
        timeout(limit, async {
            loop {
                let snapshot = self.status().await?;
                if let Some(ip) = snapshot
                    .rows
                    .iter()
                    .find(|row| row.id == self.id && row.running)
                    .and_then(|row| row.ip.as_deref())
                {
                    return ip
                        .split('/')
                        .next()
                        .ok_or(Error::Protocol)?
                        .parse()
                        .map_err(|_| Error::Protocol);
                }
                sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .map_err(|_| Error::Timeout)?
    }

    pub async fn disconnect(mut self) -> Result<(), Error> {
        drop(self.child.stdin.take());
        let status = timeout(Duration::from_secs(10), self.child.wait())
            .await
            .map_err(|_| Error::Timeout)??;
        if !status.success() {
            return Err(Error::Fault);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lookup_respects_domain_and_ambiguous_peers() {
        let mut row: Interface = serde_json::from_value(serde_json::json!({
            "id":Uuid::nil(), "running":true, "ip":"10.0.0.2/24", "rx":0,"tx":0,
            "magicDnsName":"runner.home.arpa", "magicDnsDomain":"home.arpa",
            "routes":[{"host":"nas","ip":"10.0.0.3/24","direct":true}]
        }))
        .unwrap();
        assert_eq!(
            row.resolve_magic_dns("NAS.home.arpa.").unwrap(),
            Some(Ipv4Addr::new(10, 0, 0, 3))
        );
        assert_eq!(
            row.resolve_magic_dns("runner.home.arpa").unwrap(),
            Some(Ipv4Addr::new(10, 0, 0, 2))
        );
        assert_eq!(row.resolve_magic_dns("nas.et.net").unwrap(), None);
        row.routes.push(Peer {
            host: "NAS".into(),
            ip: Some("10.0.0.4".into()),
            direct: false,
        });
        assert!(matches!(
            row.resolve_magic_dns("nas.home.arpa"),
            Err(Error::AmbiguousName)
        ));
        row.magic_dns_domain = None;
        assert_eq!(row.resolve_magic_dns("runner.home.arpa").unwrap(), None);
    }
    #[test]
    fn requires_secure_origin_and_preserves_prefix() {
        assert!(hub_url("http://hub.example.org").is_err());
        assert!(hub_url("https://user@example.org").is_err());
        assert_eq!(
            hub_url("http://127.0.0.1:8000/base/").unwrap().path(),
            "/base/api/sdk/v1/tunnels"
        );
    }
    #[test]
    fn credentials_round_trip() {
        let secret = serde_json::json!({"base":"https://example.org","device":{"id":Uuid::nil(),"machine":Uuid::nil(),"name":"runner","network":1,"token":format!("tmp_0_{}",Uuid::nil().simple()),"endpoint":"tcp://localhost:22020"}}).to_string();
        let tunnel = Tunnel::restore(&secret).unwrap();
        assert_eq!(
            Tunnel::restore(&tunnel.export().unwrap())
                .unwrap()
                .network(),
            1
        );
        assert!(Tunnel::restore(&secret.replace("tcp://", "https://")).is_err());
    }
}
