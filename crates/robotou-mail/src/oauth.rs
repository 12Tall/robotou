//! OAuth2 sign-in for Microsoft (Outlook.com, Microsoft 365) and Google (Gmail), which no longer
//! take, or prefer not to take, passwords over IMAP and SMTP.
//!
//! The flow is the one for desktop apps (RFC 8252): robotou listens on a loopback port, opens the
//! provider's sign-in page in the browser with a PKCE challenge, and the browser comes back to
//! the port with a code, which is exchanged for tokens. The refresh token is kept in the sealed
//! vault; access tokens last about an hour and are refreshed as needed.
//!
//! Each provider needs a client ID: an app registered by the user (Azure "Mobile and desktop"
//! with redirect `http://localhost`, or a Google "Desktop app", whose secret is not secret).

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;
use zeroize::Zeroizing;

/// An OAuth2 provider robotou can sign in with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Microsoft,
    Google,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Provider::Microsoft => "Microsoft",
            Provider::Google => "Google",
        }
    }

    /// The provider's sign-in and token addresses.
    pub fn endpoints(self) -> Endpoints {
        match self {
            Provider::Microsoft => Endpoints {
                authorize: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize".into(),
                token: "https://login.microsoftonline.com/common/oauth2/v2.0/token".into(),
            },
            Provider::Google => Endpoints {
                authorize: "https://accounts.google.com/o/oauth2/v2/auth".into(),
                token: "https://oauth2.googleapis.com/token".into(),
            },
        }
    }

    /// What the tokens may do: IMAP and SMTP, and a refresh token.
    fn scope(self) -> &'static str {
        match self {
            Provider::Microsoft => {
                "https://outlook.office.com/IMAP.AccessAsUser.All \
                 https://outlook.office.com/SMTP.Send offline_access"
            }
            Provider::Google => "https://mail.google.com/",
        }
    }

    /// The loopback address the browser comes back to. Microsoft matches `localhost` with any
    /// port; Google wants the IP.
    fn redirect(self, port: u16) -> String {
        match self {
            Provider::Microsoft => format!("http://localhost:{port}"),
            Provider::Google => format!("http://127.0.0.1:{port}"),
        }
    }
}

/// Thunderbird's client ID for Microsoft: public, in Thunderbird's own source, and used when no
/// app registration of the user's own is given. Microsoft's sign-in page then names Thunderbird;
/// a Microsoft 365 organisation may need its admin to allow Thunderbird.
pub const THUNDERBIRD_MICROSOFT: &str = "9e5f94bc-e8a4-4e73-b8be-63364c29d753";

/// Where a provider signs in and hands out tokens (replaced in tests).
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub authorize: String,
    pub token: String,
}

/// An app registration: its client ID, and for Google its (not secret) client secret.
#[derive(Clone)]
pub struct Client {
    pub provider: Provider,
    pub endpoints: Endpoints,
    pub id: String,
    pub secret: Option<Zeroizing<String>>,
}

impl Client {
    pub fn new(provider: Provider, id: &str, secret: Option<&str>) -> Self {
        Self {
            provider,
            endpoints: provider.endpoints(),
            id: id.trim().to_string(),
            secret: secret
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Zeroizing::new(s.to_string())),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("sign-in: {0}")]
    Io(#[from] std::io::Error),
    #[error("sign-in was refused: {0}")]
    Refused(String),
    #[error("sign-in timed out: the browser did not come back")]
    Timeout,
    #[error("sign-in answer did not match the request (state); try again")]
    State,
    #[error("token request failed: {0}")]
    Token(String),
}

/// Tokens from the provider.
pub struct Tokens {
    pub access: Zeroizing<String>,
    /// A new refresh token, when the provider sends one (Microsoft does each time).
    pub refresh: Option<Zeroizing<String>>,
    /// Unix seconds the access token stops working.
    pub expires_at: u64,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn random_text(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::getrandom(&mut buf).expect("the OS gives random bytes");
    URL_SAFE_NO_PAD.encode(buf)
}

/// A sign-in under way: the browser has (or will be) sent to [`SignIn::url`], and
/// [`SignIn::finish`] waits for it to come back.
pub struct SignIn {
    client: Client,
    listener: TcpListener,
    redirect: String,
    verifier: Zeroizing<String>,
    state: String,
    url: String,
}

impl SignIn {
    /// Listens on a loopback port and makes the sign-in address for `login` (a hint for the
    /// account chooser).
    pub fn start(client: Client, login: &str) -> Result<Self, OAuthError> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let redirect = client.provider.redirect(port);
        let verifier = Zeroizing::new(random_text(48));
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = random_text(16);
        let mut url = Url::parse(&client.endpoints.authorize)
            .map_err(|e| OAuthError::Refused(format!("bad sign-in address: {e}")))?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("client_id", &client.id)
                .append_pair("response_type", "code")
                .append_pair("redirect_uri", &redirect)
                .append_pair("scope", client.provider.scope())
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256")
                .append_pair("state", &state);
            if !login.is_empty() {
                q.append_pair("login_hint", login);
            }
            if client.provider == Provider::Google {
                // A refresh token every time, not only the first.
                q.append_pair("access_type", "offline")
                    .append_pair("prompt", "consent");
            }
        }
        Ok(Self {
            client,
            listener,
            redirect,
            verifier,
            state,
            url: url.into(),
        })
    }

    /// The address to open in the browser.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Waits up to `timeout` for the browser to come back, then trades its code for tokens.
    pub fn finish(self, timeout: Duration) -> Result<Tokens, OAuthError> {
        let (_keep, none) = std::sync::mpsc::channel();
        self.finish_or_pasted(timeout, none)
    }

    /// [`SignIn::finish`], or with the address the browser ended on, sent on `pasted`: when the
    /// redirect cannot reach this machine (robotou runs over SSH, or the provider sends the
    /// browser elsewhere), its address bar still holds the code.
    pub fn finish_or_pasted(
        self,
        timeout: Duration,
        pasted: Receiver<String>,
    ) -> Result<Tokens, OAuthError> {
        let code = self.wait_for_code(timeout, &pasted)?;
        let mut form = vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code.to_string()),
            ("redirect_uri", self.redirect.clone()),
            ("code_verifier", self.verifier.to_string()),
        ];
        if self.client.provider == Provider::Microsoft {
            form.push(("scope", self.client.provider.scope().to_string()));
        }
        token_request(&self.client, form)
    }

    fn wait_for_code(
        &self,
        timeout: Duration,
        pasted: &Receiver<String>,
    ) -> Result<Zeroizing<String>, OAuthError> {
        let end = Instant::now() + timeout;
        self.listener.set_nonblocking(true)?;
        loop {
            if let Ok(text) = pasted.try_recv() {
                match self.code_in(&pasted_url(&text)?) {
                    Some(answer) => return answer,
                    None => {
                        return Err(OAuthError::Refused(
                            "the pasted address holds no code".into(),
                        ))
                    }
                }
            }
            match self.listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    // Browsers also ask for /favicon.ico and may open spare connections: only a
                    // request with a code or an error ends the wait.
                    if let Some(answer) = self.answer(stream)? {
                        return answer;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= end {
                        return Err(OAuthError::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Reads one request from the browser: the code, the provider's refusal, or `None` for a
    /// request that is neither.
    #[allow(clippy::type_complexity)]
    fn answer(
        &self,
        mut stream: TcpStream,
    ) -> Result<Option<Result<Zeroizing<String>, OAuthError>>, OAuthError> {
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut line = String::new();
        if BufReader::new(&stream).read_line(&mut line).is_err() {
            return Ok(None);
        }
        let target = line.split_whitespace().nth(1).unwrap_or("/");
        let url = Url::parse(&format!("http://localhost{target}"))
            .map_err(|e| OAuthError::Refused(e.to_string()))?;
        let Some(result) = self.code_in(&url) else {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            return Ok(None);
        };
        let page = match &result {
            Ok(_) => "Signed in. You can close this window and go back to robotou.",
            Err(_) => "Sign-in did not finish. Go back to robotou for details.",
        };
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
            page.len()
        );
        Ok(Some(result))
    }

    /// The code in a redirect address, the provider's refusal, or `None` when it holds neither.
    fn code_in(&self, url: &Url) -> Option<Result<Zeroizing<String>, OAuthError>> {
        let get = |name: &str| {
            url.query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.into_owned())
        };
        if let Some(error) = get("error") {
            let detail = get("error_description").unwrap_or_default();
            Some(Err(OAuthError::Refused(
                format!("{error} {detail}").trim().to_string(),
            )))
        } else {
            get("code").map(|code| {
                if get("state").as_deref() == Some(self.state.as_str()) {
                    Ok(Zeroizing::new(code))
                } else {
                    Err(OAuthError::State)
                }
            })
        }
    }
}

/// An address pasted from the browser: whole (`https://localhost/?code=…`), or only its query.
fn pasted_url(text: &str) -> Result<Url, OAuthError> {
    let text = text.trim();
    Url::parse(text)
        .or_else(|_| {
            Url::parse(&format!(
                "http://localhost/?{}",
                text.trim_start_matches('?')
            ))
        })
        .map_err(|e| OAuthError::Refused(format!("not an address: {e}")))
}

/// A new access token from a refresh token.
pub fn refresh(client: &Client, refresh_token: &str) -> Result<Tokens, OAuthError> {
    let mut form = vec![
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", refresh_token.to_string()),
    ];
    if client.provider == Provider::Microsoft {
        form.push(("scope", client.provider.scope().to_string()));
    }
    token_request(client, form)
}

fn token_request(client: &Client, mut form: Vec<(&str, String)>) -> Result<Tokens, OAuthError> {
    #[derive(Deserialize)]
    struct Answer {
        access_token: Option<String>,
        refresh_token: Option<String>,
        expires_in: Option<u64>,
        error: Option<String>,
        error_description: Option<String>,
    }
    form.push(("client_id", client.id.clone()));
    if let Some(secret) = &client.secret {
        form.push(("client_secret", secret.to_string()));
    }
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .build(),
    );
    let pairs: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut response = agent
        .post(&client.endpoints.token)
        .send_form(pairs)
        .map_err(|e| OAuthError::Token(e.to_string()))?;
    let status = response.status().as_u16();
    let body = Zeroizing::new(
        response
            .body_mut()
            .read_to_string()
            .map_err(|e| OAuthError::Token(e.to_string()))?,
    );
    let answer: Answer = serde_json::from_str(&body)
        .map_err(|_| OAuthError::Token(format!("HTTP {status}: not a token answer")))?;
    match answer.access_token {
        Some(access) if status < 300 => Ok(Tokens {
            access: Zeroizing::new(access),
            refresh: answer.refresh_token.map(Zeroizing::new),
            // A minute early, so a token is not used as it runs out.
            expires_at: now() + answer.expires_in.unwrap_or(3600).saturating_sub(60),
        }),
        _ => Err(OAuthError::Token(
            format!(
                "HTTP {status} {} {}",
                answer.error.unwrap_or_default(),
                answer.error_description.unwrap_or_default()
            )
            .trim()
            .to_string(),
        )),
    }
}

/// The SASL XOAUTH2 initial response for `user` with `token` (before base64).
pub fn xoauth2(user: &str, token: &str) -> Zeroizing<String> {
    Zeroizing::new(format!("user={user}\x01auth=Bearer {token}\x01\x01"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// A token endpoint that answers one request with `body` and returns what it was sent.
    fn token_server(status: u16, body: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut sent = vec![0; length];
            reader.read_exact(&mut sent).unwrap();
            write!(
                s,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            String::from_utf8(sent).unwrap()
        });
        (url, handle)
    }

    fn client(token: &str) -> Client {
        let mut c = Client::new(Provider::Microsoft, " my-client-id ", None);
        c.endpoints.authorize = "https://login.example/authorize".into();
        c.endpoints.token = token.into();
        c
    }

    #[test]
    fn the_browser_comes_back_with_a_code_that_is_traded_for_tokens() {
        let (token_url, server) = token_server(
            200,
            r#"{"access_token":"at-1","refresh_token":"rt-1","expires_in":3600}"#,
        );
        let sign_in = SignIn::start(client(&token_url), "me@outlook.com").unwrap();
        let url = Url::parse(sign_in.url()).unwrap();
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(q["client_id"], "my-client-id");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["login_hint"], "me@outlook.com");
        assert!(q["scope"].contains("IMAP.AccessAsUser.All"));
        let redirect = q["redirect_uri"].clone();
        let state = q["state"].clone();
        let port = redirect.rsplit(':').next().unwrap().to_string();

        // The browser: a stray request first, then the redirect with the code.
        let browser = std::thread::spawn(move || {
            let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
            s.write_all(b"GET /favicon.ico HTTP/1.1\r\n\r\n").unwrap();
            drop(s);
            let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
            write!(s, "GET /?code=the-code&state={state} HTTP/1.1\r\n\r\n").unwrap();
            let mut page = String::new();
            s.read_to_string(&mut page).unwrap();
            page
        });
        let tokens = sign_in.finish(Duration::from_secs(10)).unwrap();
        assert!(browser.join().unwrap().contains("Signed in"));
        assert_eq!(tokens.access.as_str(), "at-1");
        assert_eq!(tokens.refresh.as_deref().map(String::as_str), Some("rt-1"));
        assert!(tokens.expires_at > now());
        let sent = server.join().unwrap();
        assert!(sent.contains("grant_type=authorization_code"), "{sent}");
        assert!(sent.contains("code=the-code") && sent.contains("code_verifier="));
        assert!(sent.contains("client_id=my-client-id"));
    }

    #[test]
    fn a_wrong_state_or_a_refusal_ends_the_sign_in() {
        let sign_in = SignIn::start(client("http://127.0.0.1:9/token"), "").unwrap();
        let url = Url::parse(sign_in.url()).unwrap();
        let port = url
            .query_pairs()
            .find(|(k, _)| k == "redirect_uri")
            .unwrap()
            .1
            .rsplit(':')
            .next()
            .unwrap()
            .to_string();
        std::thread::spawn(move || {
            let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
            s.write_all(b"GET /?code=c&state=forged HTTP/1.1\r\n\r\n")
                .unwrap();
        });
        assert!(matches!(
            sign_in.finish(Duration::from_secs(10)),
            Err(OAuthError::State)
        ));
        let sign_in = SignIn::start(client("http://127.0.0.1:9/token"), "").unwrap();
        assert!(matches!(
            sign_in.finish(Duration::from_millis(100)),
            Err(OAuthError::Timeout)
        ));
    }

    #[test]
    fn the_address_the_browser_ended_on_can_be_pasted_instead() {
        let (token_url, server) = token_server(200, r#"{"access_token":"at-2","expires_in":60}"#);
        let sign_in = SignIn::start(client(&token_url), "").unwrap();
        let state = Url::parse(sign_in.url())
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(format!(
            "  https://localhost/?code=pasted-code&state={state}\n"
        ))
        .unwrap();
        let tokens = sign_in
            .finish_or_pasted(Duration::from_secs(10), rx)
            .unwrap();
        assert_eq!(tokens.access.as_str(), "at-2");
        assert!(server.join().unwrap().contains("code=pasted-code"));
        assert_eq!(
            pasted_url("code=c&state=s").unwrap().query(),
            Some("code=c&state=s")
        );
    }

    #[test]
    fn refreshing_reports_the_providers_error() {
        let (token_url, server) = token_server(
            400,
            r#"{"error":"invalid_grant","error_description":"expired"}"#,
        );
        let err = refresh(&client(&token_url), "old")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("invalid_grant expired"), "{err}");
        assert!(server.join().unwrap().contains("grant_type=refresh_token"));
        assert_eq!(
            xoauth2("a@b.c", "tok").as_str(),
            "user=a@b.c\x01auth=Bearer tok\x01\x01"
        );
    }
}
