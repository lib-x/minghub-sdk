use super::*;
use std::io::{BufRead, Read, Write};

const CODE: &str = "SDK-1B3F-A668-0000";
fn challenge() -> serde_json::Value {
    serde_json::json!({
        "device_code":"11111111-1111-4111-8111-111111111111", "user_code":CODE,
        "expires_in":600,"interval":3,"verification_uri":"https://untrusted.invalid/"
    })
}

// Local HTTP responses with an explicit request budget; no live Hub or TUN.
fn serve(responses: Vec<(u16, serde_json::Value)>) -> String {
    serve_start(serde_json::json!({"name":"worker"}), responses)
}
fn serve_start(start: serde_json::Value, responses: Vec<(u16, serde_json::Value)>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/prefix", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for (index, (status, body)) in responses.into_iter().enumerate() {
            let mut socket = listener.accept().unwrap().0;
            let mut reader = std::io::BufReader::new(&socket);
            let mut length = 0;
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let path = if index == 0 { "start" } else { "poll" };
            assert_eq!(
                line,
                format!("POST /prefix/api/sdk/v1/device/{path} HTTP/1.1\r\n")
            );
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                let header = line.to_ascii_lowercase();
                assert!(!header.starts_with("authorization:"));
                if let Some(value) = header.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut data = vec![0; length];
            reader.read_exact(&mut data).unwrap();
            let input: serde_json::Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(
                input,
                if index == 0 {
                    start.clone()
                } else {
                    serde_json::json!({"device_code":challenge()["device_code"]})
                }
            );
            let body = body.to_string();
            write!(socket, "HTTP/1.1 {status} Test\r\nLocation: /unexpected\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    base
}

#[tokio::test]
async fn only_original_hub_and_public_code_in_link() {
    let base = serve(vec![(200, challenge())]);
    let request = WebEnrollment::start(&base, " worker ").await.unwrap();
    assert_eq!(request.verification_uri(), format!("{base}/?sdk={CODE}"));
    assert_eq!(request.user_code(), CODE);
    assert!(request.expires_in() <= Duration::from_secs(600));
    let base = serve(vec![(307, challenge())]);
    assert!(matches!(
        WebEnrollment::start(&base, "worker").await,
        Err(Error::Http(StatusCode::TEMPORARY_REDIRECT))
    ));
}

#[tokio::test]
async fn rejects_sensitive_or_misleading_names_before_sending() {
    for name in [
        "  ",
        "contains\ncontrols",
        "mhk_example",
        "host\u{202e}name",
        "\u{200b}",
    ] {
        assert!(matches!(
            WebEnrollment::start("https://hub.invalid/", name).await,
            Err(Error::InvalidDevice)
        ));
    }
}

#[tokio::test]
async fn rejects_invalid_or_unbounded_challenges() {
    use serde_json::json;
    for (key, value) in [
        ("interval", json!(0)),
        ("expires_in", json!(u64::MAX)),
        ("device_code", json!(Uuid::nil())),
        ("user_code", json!("SDK-ABCD-1234-5678&device=X")),
        ("user_code", json!("SDK-ABCD-1234-zzzz")),
    ] {
        let mut invalid = challenge();
        invalid[key] = value;
        let base = serve(vec![(200, invalid)]);
        assert!(matches!(
            WebEnrollment::start(&base, "worker").await,
            Err(Error::InvalidEnrollment)
        ));
    }
}

#[tokio::test]
async fn pending_denied_expired_and_already_claimed() {
    use serde_json::json;
    let base = serve(vec![
        (200, challenge()),
        (200, json!({"status":"pending"})),
        (200, json!({"status":"denied"})),
    ]);
    let mut request = WebEnrollment::start(&base, "worker").await.unwrap();
    request.interval = Duration::from_millis(1);
    assert!(matches!(request.wait().await, Err(Error::EnrollmentDenied)));
    let base = serve(vec![(200, challenge())]);
    let mut request = WebEnrollment::start(&base, "worker").await.unwrap();
    request.deadline = Instant::now();
    assert!(matches!(
        request.wait().await,
        Err(Error::EnrollmentExpired)
    ));
    let base = serve(vec![(200, challenge()), (410, json!({}))]);
    let mut request = WebEnrollment::start(&base, "worker").await.unwrap();
    request.interval = Duration::from_millis(1);
    assert!(matches!(
        request.wait().await,
        Err(Error::EnrollmentExpired)
    ));
}

#[tokio::test]
async fn never_forwards_or_retries_a_failed_claim() {
    for status in [StatusCode::TEMPORARY_REDIRECT, StatusCode::BAD_GATEWAY] {
        let base = serve(vec![(200, challenge()), (status.as_u16(), json!({}))]);
        let mut request = WebEnrollment::start(&base, "worker").await.unwrap();
        request.interval = Duration::from_millis(1);
        assert!(matches!(request.wait().await, Err(Error::Http(code)) if code == status));
    }
}

fn approved_device() -> serde_json::Value {
    json!({"status":"approved", "device":{
        "id":"00000000-0000-4000-8000-000000000001", "machine":"00000000-0000-4000-8000-000000000002",
        "name":"worker", "network":3, "status":"approved", "token":"tmp_fixture",
        "endpoint":"tcp://localhost:22020", "ipv4":"10.77.1.2"
    }})
}

#[tokio::test]
async fn restores_only_approved_device_matching_request() {
    use serde_json::json;
    let approved = approved_device();
    for (field, value) in [
        ("name", json!("other")),
        ("status", json!("pending")),
        ("endpoint", json!("file:///dev/null")),
    ] {
        let mut invalid = approved.clone();
        invalid["device"][field] = value;
        let base = serve(vec![(200, challenge()), (200, invalid)]);
        let mut request = WebEnrollment::start(&base, "worker").await.unwrap();
        request.interval = Duration::from_millis(1);
        assert!(matches!(request.wait().await, Err(Error::InvalidDevice)));
    }
    let base = serve(vec![(200, challenge()), (200, approved)]);
    let mut request = WebEnrollment::start(&base, "worker").await.unwrap();
    request.interval = Duration::from_millis(1);
    let device = request.wait().await.unwrap();
    let exported = device.export().unwrap();
    assert!(!exported.contains("device_code"));
    assert!(!exported.contains(CODE));
    let restored = Tunnel::restore(&exported).unwrap();
    assert_eq!(restored.id(), device.id());
    assert_eq!(restored.name(), "worker");
    assert_eq!(restored.network(), 3);
}

#[tokio::test]
async fn explicit_terminal_scope_does_not_fall_back_to_generic_enrollment() {
    let input = json!({"name":"worker","service":"neko-terminal/v1"});
    // An older or incompatible service might silently ignore the request.
    for reply in [None, Some("neko-terminal/v2")] {
        let mut unsupported = challenge();
        if let Some(scope) = reply {
            unsupported["service"] = json!(scope);
        }
        let base = serve_start(input.clone(), vec![(200, unsupported)]);
        assert!(matches!(
            WebEnrollment::start_neko_terminal(&base, "worker").await,
            Err(Error::InvalidEnrollment)
        ));
    }
    let mut scoped = challenge();
    scoped["service"] = input["service"].clone();
    let base = serve(vec![(200, scoped.clone())]);
    assert!(matches!(
        WebEnrollment::start(&base, "worker").await,
        Err(Error::InvalidEnrollment)
    ));
    let base = serve_start(input.clone(), vec![(200, scoped)]);
    let request = WebEnrollment::start_neko_terminal(&base, "worker")
        .await
        .unwrap();
    assert_eq!(request.verification_uri(), format!("{base}/?sdk={CODE}"));
    let base = serve_start(input, vec![(422, json!({}))]);
    assert!(matches!(
        WebEnrollment::start_neko_terminal(&base, "worker").await,
        Err(Error::Http(StatusCode::UNPROCESSABLE_ENTITY))
    ));
}

#[tokio::test]
async fn claimed_scope_must_match_approval_request() {
    let input = json!({"name":"worker","service":"neko-terminal/v1"});
    let mut scoped = challenge();
    scoped["service"] = input["service"].clone();
    let base = serve_start(input, vec![(200, scoped), (200, approved_device())]);
    let mut request = WebEnrollment::start_neko_terminal(&base, "worker")
        .await
        .unwrap();
    request.interval = Duration::from_millis(1);
    assert!(matches!(request.wait().await, Err(Error::InvalidDevice)));
}
