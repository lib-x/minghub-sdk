# minghub-sdk

**Requires MingHub Professional or Ultimate.** The crate is public. The Free
edition does not provide API keys, SDK enrollment or SDK device access.
For API key enrollment use MingHub 0.3.51+ and ming-cli 0.1.24+. Recreate pre-0.3.51 API keys after upgrading.

Register one device on a MingHub network, check approval and start a local tunnel.
The control plane uses HTTPS. The data plane requires a trusted `ming-cli` executable
with the `sdk` command and the `ming-sdk/1` protocol. Older CLI releases do not work.
The CLI runs in the foreground with your permissions. Configure TUN access before connecting.

## Interactive enrollment without an API key

`WebEnrollment` is available in `minghub-sdk` 0.2.2 and later. It requires a
MingHub server with the `/api/sdk/v1/device/` endpoints (not in 0.3.66 or older).
Use `cargo add minghub-sdk@0.2.3` and pass a trusted Hub URL. The user signs in
**in their browser**, not in the application. A workspace owner or administrator
checks the requesting device name and comparison code, then selects a TUN network.
This grants one device slot, not console, API key or terminal access.

```no_run
use minghub_sdk::{Error, Tunnel, WebEnrollment};

async fn enroll() -> Result<Tunnel, Error> {
    let pending = WebEnrollment::start("https://hub.example.org/", "LightOS").await?;
    println!("Open {}", pending.verification_uri());
    println!("Compare {} on both devices", pending.user_code());
    pending.wait().await
}
```

Show the link and comparison code to the person enrolling the device. The
private polling code never goes into that URL. Requests expire after ten minutes
or on Hub restart. Dropping the handle stops polling. Only `pending` is retried;
a denial, expiry, HTTP error or lost response ends this attempt. A timed-out claim
may have registered a device: check the console before starting over.
Store `Tunnel::export()` securely and use `Tunnel::restore()` on subsequent runs.

Run `cargo run --example web_connect` with `MING_HUB` set. If `MING_CLI` is set
the example also connects, disconnects, restores the same device and reconnects.
It keeps credentials in memory only; revoke the test device afterwards.

### Neko Terminal discovery

Requires **minghub-sdk 0.2.3+ and MingHub 0.3.68+**. SDK 0.2.2 and MingHub
0.3.67 support ordinary Web enrollment but not discovery.
`WebEnrollment::start_neko_terminal` requests separate permission to advertise
one `neko-terminal/v1` listener. Verify the comparison code and the extra grant
in the browser. Do not retry as an ordinary device if this request fails. An
existing generic SDK device or API key cannot advertise a terminal.

Only call `Tunnel::publish_neko_terminal(port)` for a ready listener bound to
the approved device's TUN address and interface, with sharing enabled for a
specific LightOS target. Use a port in 1024–65535. Renew the returned lease
well before `expires_in()` reaches zero (maximum 24 seconds). On shutdown,
stop accepting connections independently and call `withdraw()`; dropping the
handle alone does not send a request. Expiry, revocation and a Hub restart
can all remove the entry. The public lease ID identifies a publication, not a
user or an access token. Discovery grants neither pairing nor shell access.

```no_run
use minghub_sdk::{Error, NekoTerminalLease, Tunnel};

// The application owns the listener and separately authorizes each session.
async fn advertise(tunnel: &Tunnel, bound_port: u16) -> Result<NekoTerminalLease<'_>, Error> {
    tunnel.publish_neko_terminal(bound_port).await
}
```

## API keys for backend automation

```no_run
use minghub_sdk::{Approval, Client};
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::new("https://hub.example.org/", std::env::var("MING_API_KEY")?)?;
    let selected: i32 = std::env::var("MING_NETWORK_ID")?.parse()?;
    let networks = client.list_networks().await?;
    let network = networks.iter().find(|net| net.id == selected).ok_or("Network unavailable")?;
    let tunnel = client.create_tunnel_in(network.id, "build-runner").await?;
    let info = tunnel.status().await?;
    if info.status == Approval::Pending {
        println!("Approve device {} in MingHub", tunnel.id());
    }
    let mut connection = tunnel.connect("/usr/local/bin/ming-cli").await?;
    let ip = connection.wait_for_ip(Duration::from_secs(120)).await?;
    println!("Tunnel ready: {ip}");
    connection.disconnect().await?;
    Ok(())
}
```

Create a key in **API Keys**. The administrator selects networks and manual or
automatic approval. `list_networks()` calls `GET /api/sdk/v1/networks` and returns
only authorized networks with TUN enabled. `create_tunnel(name)` works with a
single available network. For multiple networks specify the ID explicitly or
the server returns HTTP 409. Changing scope does not revoke enrolled devices.
Keep it on a trusted backend, not in a distributed application. Only device
credentials are sent to the worker, via stdin. HTTP is allowed only on loopback.

`create_tunnel` creates a new device each time. Save `Tunnel::export()` in a
secret store and use `Tunnel::restore()` to reconnect without registering again.
Never log the exported string. Do not automatically retry a timed-out registration;
check the device list first. `Tunnel::status()` reads server approval and allocation;
`Connection::status()` reads the running worker. A timeout leaves the worker running
until disconnect or drop. Disconnect does not delete or revoke the device.
Revoking an API key stops new registrations; revoke enrolled devices separately.

Requires a MingHub server exposing `POST /api/sdk/v1/tunnels` and
`GET /api/sdk/v1/tunnels/{id}`. The SDK preserves deployment URL prefixes.
Enable Tokio's `macros` and `rt-multi-thread` features to run the example.

## Magic DNS

For an approved device, `Tunnel::magic_dns()` returns the server policy.
`Connection::interface()` reads the worker's current `magic_dns_domain` and
`magic_dns_name`. Policy changes may briefly restart the tunnel. Professional
uses `et.net`. Ultimate supports a network administrator's custom suffix.

```no_run
use minghub_sdk::{Connection, Error, MagicDnsMode, Tunnel};

async fn configure(tunnel: &Tunnel, connection: &mut Connection) -> Result<(), Error> {
    tunnel.set_magic_dns_hostname(Some("builder")).await?;
    let dns = tunnel.set_magic_dns(MagicDnsMode::Enabled).await?;
    let target = format!("nas.{}", dns.domain);
    if let Some(ip) = connection.resolve_magic_dns(&target).await? {
        println!("{target}: {ip}");
    }
    Ok(())
}
```

Use `MagicDnsMode::Disabled` to turn DNS off or `MagicDnsMode::Inherit` to
remove the device override. `set_magic_dns_hostname(None)` removes the name
override. Pass a 1–32 character ASCII hostname label, not a full domain.
`resolve_magic_dns` only searches the local interface and current peer routes.
It returns `None` for a missing name or disabled DNS, rejects ambiguous matches,
and never falls back to a public resolver. System DNS integration is separate.
