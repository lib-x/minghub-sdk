//! One short-lived advertisement, not a transport, pairing or access grant.
use super::*;
use serde_json::json;
use tokio::time::Instant;

#[derive(Deserialize)]
struct Lease {
    lease_id: Uuid,
    ttl_ms: u64,
}

impl Lease {
    fn deadline(&self, started: Instant) -> Result<Instant, Error> {
        if self.lease_id.get_version_num() != 4
            || self.lease_id.get_variant() != uuid::Variant::RFC4122
            || !(1..=24_000).contains(&self.ttl_ms)
        {
            return Err(Error::InvalidLease);
        }
        // Count round-trip time against the lease. Never assume a new local
        // TTL just because a delayed response arrived.
        let deadline = started + Duration::from_millis(self.ttl_ms);
        if Instant::now() >= deadline {
            return Err(Error::InvalidLease);
        }
        Ok(deadline)
    }
}

/// A service advertisement owned by one device. Renew only while the original
/// listener is bound to its TUN and sharing is enabled. Dropping this handle
/// performs no I/O; call [`Self::withdraw`] to remove the entry immediately.
#[must_use = "withdraw the advertisement when sharing stops, or it will remain until expiry"]
pub struct NekoTerminalLease<'a> {
    tunnel: &'a Tunnel,
    id: Uuid,
    deadline: Instant,
}

impl Tunnel {
    async fn terminal_request<T: serde::de::DeserializeOwned>(
        &self,
        change: serde_json::Value,
    ) -> Result<T, Error> {
        let mut url = self.device_url()?;
        url.path_segments_mut()
            .map_err(|_| Error::InvalidHub)?
            .push("neko-terminal");
        send(
            self.http
                .post(url)
                .bearer_auth(&self.credentials.device.token)
                .json(&change),
        )
        .await
    }

    /// Publish a ready, device-bound listener. Requires the separate grant from
    /// [`WebEnrollment::start_neko_terminal`]. The Hub resolves the node and IP
    /// from the device credentials, not caller-supplied addresses.
    pub async fn publish_neko_terminal(&self, port: u16) -> Result<NekoTerminalLease<'_>, Error> {
        if port < 1024 {
            return Err(Error::InvalidLease);
        }
        let started = Instant::now();
        let lease: Lease = self
            .terminal_request(json!({"action":"publish","port":port}))
            .await?;
        Ok(NekoTerminalLease {
            tunnel: self,
            id: lease.lease_id,
            deadline: lease.deadline(started)?,
        })
    }
}

impl NekoTerminalLease<'_> {
    /// Public instance identifier, never a credential.
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Conservative local lifetime; revocation may end it sooner.
    pub fn expires_in(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Extend only this instance, never silently replace a stopped service.
    pub async fn renew(&mut self) -> Result<(), Error> {
        let started = Instant::now();
        if started >= self.deadline {
            return Err(Error::InvalidLease);
        }
        let next: Lease = self
            .tunnel
            .terminal_request(json!({"action":"renew","lease_id":self.id}))
            .await?;
        if next.lease_id != self.id {
            return Err(Error::InvalidLease);
        }
        self.deadline = next.deadline(started)?;
        Ok(())
    }

    /// Request immediate removal. A missing confirmation is an error, not a
    /// successful withdrawal; stop accepting connections independently.
    pub async fn withdraw(self) -> Result<(), Error> {
        #[derive(Deserialize)]
        struct Removed {
            withdrawn: bool,
        }
        let reply: Removed = self
            .tunnel
            .terminal_request(json!({"action":"withdraw","lease_id":self.id}))
            .await?;
        if !reply.withdrawn {
            return Err(Error::InvalidLease);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_expired_unbounded_or_malformed_lease() {
        let started = Instant::now();
        let id = "11111111-1111-4111-8111-111111111111".parse().unwrap();
        let wrong_variant = "11111111-1111-4111-0111-111111111111".parse().unwrap();
        for (lease_id, ttl_ms) in [
            (Uuid::nil(), 24_000),
            (wrong_variant, 24_000),
            (id, 0),
            (id, 24_001),
            (id, u64::MAX),
        ] {
            assert!(Lease { lease_id, ttl_ms }.deadline(started).is_err());
        }
        let lease = Lease {
            lease_id: id,
            ttl_ms: 24_000,
        };
        assert_eq!(
            lease.deadline(started).unwrap(),
            started + Duration::from_secs(24)
        );
        assert!(lease.deadline(started - Duration::from_secs(24)).is_err());
    }
}
