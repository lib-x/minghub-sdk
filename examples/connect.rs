use minghub_sdk::{Client, Tunnel};
use std::{env, time::Duration};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::new(&env::var("MING_HUB")?, env::var("MING_API_KEY")?)?;
    let tunnel = client.create_tunnel("sdk-example").await?;
    println!("Device {}: {:?}", tunnel.id(), tunnel.status().await?);
    let restored = Tunnel::restore(&tunnel.export()?)?;
    let mut connection = restored.connect(env::var("MING_CLI")?).await?;
    let ip = connection.wait_for_ip(Duration::from_secs(30)).await?;
    println!("Connected: {ip}");
    assert_eq!(Some(ip), restored.status().await?.ipv4);
    connection.disconnect().await?;
    println!("Disconnected");
    Ok(())
}
