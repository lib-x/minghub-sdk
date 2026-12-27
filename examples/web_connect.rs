use minghub_sdk::{Approval, Tunnel, WebEnrollment};
use std::{env, time::Duration};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let request = WebEnrollment::start(&env::var("MING_HUB")?, "sdk-web-example").await?;
    println!("Open {}", request.verification_uri());
    println!("Compare: {}", request.user_code());
    let tunnel = request.wait().await?;
    let status = tunnel.status().await?;
    if status.status != Approval::Approved {
        return Err("Device no longer approved".into());
    }
    println!("Device {} approved", tunnel.id());
    let Some(cli) = env::var_os("MING_CLI") else {
        return Ok(());
    };
    // In a real app persist this in secret storage before attempting to connect.
    let saved = tunnel.export()?;
    for device in [tunnel, Tunnel::restore(&saved)?] {
        let mut connection = device.connect(&cli).await?;
        let ip = connection.wait_for_ip(Duration::from_secs(30)).await?;
        if Some(ip) != status.ipv4 || Some(ip) != device.status().await?.ipv4 {
            return Err("Tunnel IP differs from the approved device IP".into());
        }
        println!("Connected: {ip}");
        connection.disconnect().await?;
    }
    Ok(())
}
