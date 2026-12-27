use super::*;
use serde_json::json;
use tokio::time::{Instant, timeout_at};

const NEKO_TERMINAL: &str = "neko-terminal/v1";

#[derive(Deserialize)]
struct Challenge {
    device_code: Uuid,
    user_code: String,
    expires_in: u64,
    interval: u64,
    service: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Poll {
    Pending,
    Denied,
    Approved {
        device: ApprovedDevice,
        service: Option<String>,
    },
}

#[derive(Deserialize)]
struct ApprovedDevice {
    status: Approval,
    #[serde(flatten)]
    data: Device,
}

/// A single pending enrollment. Display the link and comparison code, then
/// consume this handle with [`Self::wait`]. The private poll key stays here.
pub struct WebEnrollment {
    http: reqwest::Client,
    base: String,
    name: String,
    verification: Url,
    challenge: Challenge,
    deadline: Instant,
    interval: Duration,
}

impl WebEnrollment {
    /// Request approval for one device. The user authenticates in a browser,
    /// never in the calling application. `base` must point to a trusted Hub.
    pub async fn start(base: &str, name: &str) -> Result<Self, Error> {
        Self::request(base, name, None).await
    }

    /// Request a dedicated LightOS device with permission to advertise one
    /// Neko Terminal service. This is a separate, explicit browser approval;
    /// it does not authorize any terminal access. Never retry as a generic
    /// enrollment if the Hub does not support this scope.
    pub async fn start_neko_terminal(base: &str, name: &str) -> Result<Self, Error> {
        Self::request(base, name, Some(NEKO_TERMINAL)).await
    }

    async fn request(base: &str, name: &str, service: Option<&str>) -> Result<Self, Error> {
        let url = hub_url(base)?;
        let name = name.trim();
        // The Hub displays this to an approver. Reject key-like strings,
        // invisible padding and direction overrides before sending anything.
        if name.is_empty()
            || name.len() > 100
            || name.contains("mhk_")
            || name.chars().any(|c| {
                c.is_control()
                    || matches!(c, '\u{00ad}' | '\u{061c}' | '\u{200b}'..='\u{200f}'
                    | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
            })
        {
            return Err(Error::InvalidDevice);
        }
        let http = http()?;
        let started = Instant::now();
        let mut body = json!({"name":name});
        if let Some(scope) = service {
            body["service"] = json!(scope);
        }
        let challenge: Challenge = send(
            http.post(url.join("device/start").map_err(|_| Error::InvalidHub)?)
                .json(&body),
        )
        .await?;
        let mut parts = challenge.user_code.split('-');
        if challenge.service.as_deref() != service
            || parts.next() != Some("SDK")
            || !(0..3).all(|_| {
                parts.next().is_some_and(|part| {
                    part.len() == 4
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
                })
            })
            || parts.next().is_some()
            || challenge.device_code.get_version_num() != 4
            || !(1..=60).contains(&challenge.interval)
            || challenge.interval >= challenge.expires_in
            || challenge.expires_in > 600
        {
            return Err(Error::InvalidEnrollment);
        }
        // Derive both destinations from the validated, caller-supplied origin.
        // Never forward the poll secret to a URL supplied by the server.
        let mut verification = url.join("../../../").map_err(|_| Error::InvalidHub)?;
        verification
            .query_pairs_mut()
            .append_pair("sdk", &challenge.user_code);
        Ok(Self {
            http,
            base: base.into(),
            name: name.into(),
            verification,
            deadline: started + Duration::from_secs(challenge.expires_in),
            interval: Duration::from_secs(challenge.interval),
            challenge,
        })
    }

    /// Public comparison code. Ask the user to check it on both screens.
    pub fn user_code(&self) -> &str {
        &self.challenge.user_code
    }

    /// Browser URL on the original Hub. Contains no private polling code.
    pub fn verification_uri(&self) -> &str {
        self.verification.as_str()
    }

    /// Remaining local validity. The Hub can invalidate the request earlier.
    pub fn expires_in(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Wait for a single decision. Only explicit pending responses are polled
    /// again. A lost response may already have consumed a device slot.
    pub async fn wait(self) -> Result<Tunnel, Error> {
        let poll = hub_url(&self.base)?
            .join("device/poll")
            .map_err(|_| Error::InvalidHub)?;
        let body = json!({"device_code":self.challenge.device_code});
        loop {
            if self.expires_in() <= self.interval {
                return Err(Error::EnrollmentExpired);
            }
            sleep(self.interval).await;
            if self.expires_in().is_zero() {
                return Err(Error::EnrollmentExpired);
            }
            let request = self.http.post(poll.clone()).json(&body);
            let response = timeout_at(self.deadline, send::<Poll>(request))
                .await
                .map_err(|_| Error::EnrollmentExpired)?;
            match response {
                Ok(Poll::Pending) => continue,
                Ok(Poll::Denied) => return Err(Error::EnrollmentDenied),
                Err(Error::Http(StatusCode::GONE)) => return Err(Error::EnrollmentExpired),
                Err(err) => return Err(err),
                Ok(Poll::Approved { device, service }) => {
                    if service != self.challenge.service
                        || device.status != Approval::Approved
                        || device.data.name != self.name
                        || device.data.id.is_nil()
                        || device.data.machine.is_nil()
                        || device.data.network <= 0
                    {
                        return Err(Error::InvalidDevice);
                    }
                    return Tunnel::from_parts(
                        self.http,
                        Credentials {
                            base: self.base,
                            device: device.data,
                        },
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
