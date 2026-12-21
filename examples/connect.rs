use minghub_sdk::{Client, MagicDnsMode, Tunnel};
use std::{env, time::Duration};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::new(&env::var("MING_HUB")?, env::var("MING_API_KEY")?)?;
    let label = env::var("MING_DNS_LABEL").ok();
    let tunnel = client
        .create_tunnel(label.as_deref().unwrap_or("sdk-example"))
        .await?;
    println!("Device {}: {:?}", tunnel.id(), tunnel.status().await?);
    let restored = Tunnel::restore(&tunnel.export()?)?;
    let mut connection = restored.connect(env::var("MING_CLI")?).await?;
    let ip = connection.wait_for_ip(Duration::from_secs(30)).await?;
    println!("Connected: {ip}");
    assert_eq!(Some(ip), restored.status().await?.ipv4);
    connection.disconnect().await?;
    println!("Disconnected");
    if let Some(label) = label {
        restored.set_magic_dns_hostname(Some(&label)).await?;
        let dns = restored.set_magic_dns(MagicDnsMode::Enabled).await?;
        assert!(dns.enabled);
        assert_eq!(
            restored.magic_dns().await?.name,
            Some(format!("{label}.{}", dns.domain))
        );
        restored.set_magic_dns(MagicDnsMode::Inherit).await?;
    }
    Ok(())
}
