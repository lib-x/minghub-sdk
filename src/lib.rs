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

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("expected an HTTPS hub URL or loopback HTTP URL")]
    InvalidHub,
    #[error("invalid device credentials or registration")]
    InvalidDevice,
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

    pub async fn create_tunnel(&self, name: &str) -> Result<Tunnel, Error> {
        let device = send(
            self.http
                .post(hub_url(&self.base)?)
                .bearer_auth(&self.key)
                .json(&serde_json::json!({"name":name})),
        )
        .await?;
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
}

#[derive(Debug, Deserialize)]
pub struct DeviceStatus {
    pub status: Approval,
    pub ipv4: Option<Ipv4Addr>,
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

    pub async fn status(&self) -> Result<DeviceStatus, Error> {
        let mut url = hub_url(&self.credentials.base)?;
        url.path_segments_mut()
            .map_err(|_| Error::InvalidHub)?
            .push(&self.id().to_string());
        send(
            self.http
                .get(url)
                .bearer_auth(&self.credentials.device.token),
        )
        .await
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
