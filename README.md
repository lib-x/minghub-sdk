# minghub-sdk

Register one device on a MingHub network, check approval and start a local tunnel.
The control plane uses HTTPS. The data plane requires a trusted `ming-cli` executable
with the `sdk` command and the `ming-sdk/1` protocol. Older CLI releases do not work.
The CLI runs in the foreground with your permissions. Configure TUN access before connecting.

```no_run
use minghub_sdk::{Approval, Client};
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::new("https://hub.example.org/", std::env::var("MING_API_KEY")?)?;
    let tunnel = client.create_tunnel("build-runner").await?;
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

Create the API key in the network's **API Keys** tab. The administrator chooses
manual or automatic approval. A key cannot register devices on other networks.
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
