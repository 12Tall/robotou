//! Login using an independently registered Quark agent. Only a URL returned by
//! Quark is sent to the renderer. Page codes and grants remain in this worker.
use super::*;

pub(super) const QR_PAGE: &str = "/agent/v1/get_authorize_page_url";
pub(super) const QR_STATUS: &str = "/agent/v1/oauth/get_aac_by_pagecode";
pub(super) const QR_EXCHANGE: &str = "/agent/v1/oauth/agent_auth_code";
const DEVICE: &str = "Robotou";
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_WAIT: Duration = Duration::from_secs(60);

pub struct QrApp {
    id: String,
    agent: String,
    signing: Zeroizing<String>,
    device: String,
}

impl QrApp {
    pub fn new(id: String, agent: String, signing: Zeroizing<String>) -> Result<Self> {
        if !Client::valid_id(&id)
            || !Client::valid_id(&agent)
            || signing.is_empty()
            || signing.contains(['\r', '\n'])
        {
            return Err(Failure::Configuration);
        }
        Ok(Self {
            id,
            agent,
            signing,
            device: Uuid::new_v4().to_string(),
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    // A separate keyring item prevents mixing browser and QR credentials.
    pub fn load(id: &str) -> Result<Self> {
        if !Client::valid_id(id) {
            return Err(Failure::Configuration);
        }
        let saved = read_secret(id, "qr")?;
        let (agent, device, signing, _) = unpack(&saved)?;
        let mut app = Self::new(id.into(), agent.into(), Zeroizing::new(signing.into()))?;
        app.device = device.into();
        Ok(app)
    }

    pub fn connect(id: &str) -> Result<Client> {
        if !Client::valid_id(id) {
            return Err(Failure::Configuration);
        }
        let saved = read_secret(id, "qr")?;
        let (_, _, signing, token) = unpack(&saved)?;
        Ok(Client::with_keys(
            id.into(),
            Zeroizing::new(signing.into()),
            Some(Zeroizing::new(token.into())),
        ))
    }

    pub fn authorize(
        &self,
        stop: &AtomicBool,
        show: impl FnOnce(&str, Instant) -> bool,
        accept: impl FnOnce() -> bool,
    ) -> Result<Client> {
        let mut client = Client::with_keys(self.id.clone(), self.signing.clone(), None);
        client.http = ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(12)))
            .build()
            .into();
        let access = self.run(&client, stop, POLL_INTERVAL, show)?;
        check_cancel(stop)?;
        let saved = Zeroizing::new(format!(
            "{}\n{}\n{}\n{}",
            self.agent,
            self.device,
            self.signing.as_str(),
            access.as_str()
        ));
        unpack(&saved)?;
        if !accept() {
            return Err(Failure::Cancelled);
        }
        check_cancel(stop)?;
        secret(&self.id, "qr")?
            .set_password(&saved)
            .map_err(|_| Failure::Configuration)?;
        Ok(Client::with_keys(
            self.id.clone(),
            self.signing.clone(),
            Some(access),
        ))
    }

    fn run(
        &self,
        client: &Client,
        stop: &AtomicBool,
        interval: Duration,
        show: impl FnOnce(&str, Instant) -> bool,
    ) -> Result<Zeroizing<String>> {
        check_cancel(stop)?;
        // No workspace path, host name, browser session or previous access token.
        let page = client.post(
            QR_PAGE,
            json!({
                "client_id":self.id, "agent_id":self.agent,
                "client_device_id":self.device,"device_name":DEVICE
            }),
        )?;
        check_cancel(stop)?;
        let url = field(&page, "authorize_page_url")?;
        let page_code = Zeroizing::new(field(&page, "page_code")?.to_owned());
        validate_page(url)?;
        let ttl = page
            .get("expires_in")
            .and_then(Value::as_u64)
            .map(Duration::from_secs)
            .unwrap_or(MAX_WAIT)
            .min(MAX_WAIT);
        if ttl.is_zero() {
            return Err(Failure::Expired);
        }
        let end = Instant::now() + ttl;
        if !show(url, end) {
            return Err(Failure::Cancelled);
        }
        let grant = loop {
            check_login(stop, end)?;
            let status = client.request(QR_STATUS, None, &[("page_code", &page_code)])?;
            check_login(stop, end)?;
            match field(&status, "status")? {
                "success" => break Zeroizing::new(field(&status, "agent_auth_code")?.to_owned()),
                "denied" | "cancelled" | "rejected" | "access_denied" => {
                    return Err(Failure::Denied)
                }
                "expired" | "timeout" => return Err(Failure::Expired),
                _ => {
                    // Unrecognized states never count as approval.
                    let wait = interval.min(end.saturating_duration_since(Instant::now()));
                    if wait_gap(wait, stop, end).is_err() {
                        check_cancel(stop)?;
                        return Err(Failure::Expired);
                    }
                }
            }
        };
        check_login(stop, end)?;
        let response = client.request(
            QR_EXCHANGE,
            None,
            &[
                ("agent_auth_code", &grant),
                ("client_device_id", &self.device),
                ("device_name", DEVICE),
                ("agent_id", &self.agent),
            ],
        )?;
        check_login(stop, end)?;
        Ok(Zeroizing::new(field(&response, "access_token")?.to_owned()))
    }
}

fn wait_gap(gap: Duration, stop: &AtomicBool, end: Instant) -> Result<()> {
    let now = Instant::now();
    if gap >= end.saturating_duration_since(now) {
        return Err(Failure::Cancelled);
    }
    let ready = now + gap;
    loop {
        check(stop, end)?;
        let remaining = ready.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

fn check_cancel(stop: &AtomicBool) -> Result<()> {
    if stop.load(Ordering::Acquire) {
        Err(Failure::Cancelled)
    } else {
        Ok(())
    }
}
fn check_login(stop: &AtomicBool, end: Instant) -> Result<()> {
    check_cancel(stop)?;
    if Instant::now() >= end {
        Err(Failure::Expired)
    } else {
        Ok(())
    }
}

fn unpack(saved: &str) -> Result<(&str, &str, &str, &str)> {
    let mut parts = saved.split('\n');
    let (Some(agent), Some(device), Some(key), Some(token), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(Failure::Configuration);
    };
    if !Client::valid_id(agent)
        || Uuid::parse_str(device).is_err()
        || key.is_empty()
        || token.is_empty()
    {
        return Err(Failure::Configuration);
    }
    Ok((agent, device, key, token))
}

fn validate_page(raw: &str) -> Result<()> {
    if raw.len() > 4096 || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(Failure::Invalid);
    }
    let url = endpoint(raw, false)?;
    if url.path() == "/"
        && url.query().unwrap_or_default().is_empty()
        && url.fragment().unwrap_or_default().is_empty()
    {
        return Err(Failure::Invalid);
    }
    let fragment = url.fragment().unwrap_or_default();
    let fragment_params = fragment.split_once('?').map_or(fragment, |(_, s)| s);
    for (key, value) in url
        .query_pairs()
        .chain(url::form_urlencoded::parse(fragment_params.as_bytes()))
    {
        let value = value.to_ascii_lowercase();
        if matches!(
            key.to_ascii_lowercase().as_str(),
            "access_token" | "refresh_token" | "client_secret" | "agent_auth_code"
        ) || value.contains("127.0.0.1")
            || value.contains("localhost")
            || value.contains("[::1]")
        {
            return Err(Failure::Invalid);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use ureq::{
        http::{Request, Response},
        middleware::{Middleware, MiddlewareNext},
        Body, SendBody,
    };

    const LINK: &str = "https://pan.quark.cn/approve?ticket=demo";
    struct Script(Mutex<std::collections::VecDeque<(&'static str, Value)>>);

    impl Middleware for Script {
        fn handle(
            &self,
            req: Request<SendBody>,
            _: MiddlewareNext,
        ) -> std::result::Result<Response<Body>, ureq::Error> {
            let (path, data) = self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected request");
            assert_eq!(req.uri().path(), path);
            assert_eq!(req.uri().host(), Some("open-api-drive.quark.cn"));
            assert_eq!(req.headers()["x-pan-client-id"], "example");
            assert!(req.headers().get("cookie").is_none());
            let url = Url::parse(&req.uri().to_string()).unwrap();
            let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
            assert!(!params.contains_key("access_token"));
            if path == QR_PAGE {
                assert_eq!(req.method(), "POST");
                let body: Value = serde_json::from_reader(req.into_body().into_reader()).unwrap();
                assert!(Uuid::parse_str(body["client_device_id"].as_str().unwrap()).is_ok());
                assert_eq!(
                    body,
                    json!({"client_id":"example","agent_id":"registered","device_name":"Robotou","client_device_id":body["client_device_id"]})
                );
            } else {
                assert_eq!(req.method(), "GET");
                if path == QR_STATUS {
                    assert_eq!(params["page_code"], "example+page");
                } else {
                    assert_eq!(path, QR_EXCHANGE);
                    assert_eq!(params["agent_auth_code"], "example+grant");
                    assert_eq!(params["agent_id"], "registered");
                }
            }
            Ok(Response::new(
                Body::builder().data(json!({"status":0,"data":data}).to_string()),
            ))
        }
    }
    fn page() -> (&'static str, Value) {
        (
            QR_PAGE,
            json!({"authorize_page_url":LINK,"page_code":"example+page"}),
        )
    }
    fn run(
        script: Vec<(&'static str, Value)>,
        stop: &AtomicBool,
        show: impl FnOnce(&str, Instant) -> bool,
    ) -> Result<Zeroizing<String>> {
        let app = QrApp::new(
            "example".into(),
            "registered".into(),
            Zeroizing::new("fixture".into()),
        )?;
        let mut c = Client::with_keys(app.id.clone(), app.signing.clone(), None);
        c.http = ureq::Agent::config_builder()
            .middleware(Script(Mutex::new(script.into())))
            .build()
            .into();
        app.run(&c, stop, Duration::ZERO, show)
    }

    #[test]
    fn only_explicit_approval_permits_exchange() {
        let token = run(
            vec![
                page(),
                (QR_STATUS, json!({"status":"pending"})),
                (
                    QR_STATUS,
                    json!({"status":"scanned","agent_auth_code":"ignore"}),
                ),
                (
                    QR_STATUS,
                    json!({"status":"success","agent_auth_code":"example+grant"}),
                ),
                (QR_EXCHANGE, json!({"access_token":"fixture"})),
            ],
            &false.into(),
            |link, end| {
                assert_eq!(link, LINK);
                assert!(end > Instant::now());
                true
            },
        )
        .unwrap();
        assert_eq!(token.as_str(), "fixture");
    }

    #[test]
    fn cancellation_and_expiry_stop_before_poll() {
        let stop = AtomicBool::new(false);
        let result = run(vec![page()], &stop, |_, _| {
            stop.store(true, Ordering::Release);
            true
        });
        assert_eq!(result.unwrap_err(), Failure::Cancelled);
        let mut expired = page();
        expired.1["expires_in"] = json!(0);
        assert_eq!(
            run(vec![expired], &false.into(), |_, _| panic!()).unwrap_err(),
            Failure::Expired
        );
        assert_eq!(
            run(vec![page()], &false.into(), |_, _| false).unwrap_err(),
            Failure::Cancelled
        );
    }

    #[test]
    fn rejected_expired_or_incomplete_grants_never_exchange() {
        for (status, failure) in [
            ("denied", Failure::Denied),
            ("expired", Failure::Expired),
            ("success", Failure::Invalid),
        ] {
            let result = run(
                vec![page(), (QR_STATUS, json!({"status":status}))],
                &false.into(),
                |_, _| true,
            );
            assert_eq!(result.unwrap_err(), failure);
        }
    }

    #[test]
    fn reject_homepage_unsafe_links_and_incomplete_profiles() {
        for invalid in [
            "https://pan.quark.cn/",
            "https://pan.quark.cn/?",
            "https://pan.quark.cn.evil.test/approve",
            "http://pan.quark.cn/approve",
            "https://user@pan.quark.cn/login",
            "https://pan.quark.cn/app?redirect=http%3A%2F%2F127.0.0.1",
            "https://pan.quark.cn/login?access_token=bad",
            "https://pan.quark.cn/#/login?client_secret=bad",
        ] {
            assert_eq!(validate_page(invalid), Err(Failure::Invalid));
        }
        assert_eq!(unpack("missing"), Err(Failure::Configuration));
        let profile = format!("registered\n{}\nfixture\nexample", Uuid::new_v4());
        assert!(unpack(&profile).is_ok());
        assert_eq!(unpack(&(profile + "\nextra")), Err(Failure::Configuration));
    }
}
