//! A mail account: its address, its IMAP and SMTP servers and how it signs in. Accounts and their
//! secrets live only in the sealed vault ([`crate::vault`]).

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::net::{Security, Server};
use crate::oauth::Provider;

/// How an account signs in.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Auth {
    /// A password or app password (IMAP LOGIN, SMTP AUTH PLAIN/LOGIN).
    Password { password: Zeroizing<String> },
    /// OAuth2 (XOAUTH2): a refresh token from signing in in the browser, and the last access
    /// token while it is good.
    #[serde(rename = "oauth2")]
    OAuth2 {
        provider: Provider,
        client_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_secret: Option<Zeroizing<String>>,
        refresh_token: Zeroizing<String>,
        #[serde(default)]
        access_token: Zeroizing<String>,
        /// Unix seconds the access token stops working.
        #[serde(default)]
        expires_at: u64,
    },
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Auth::Password { .. } => f.write_str("Auth::Password"),
            Auth::OAuth2 { provider, .. } => write!(f, "Auth::OAuth2({provider:?})"),
        }
    }
}

/// One mail account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// The address mail is sent from.
    pub address: String,
    /// The name shown beside the address on sent mail; may be empty.
    #[serde(default)]
    pub display_name: String,
    /// The user name for both servers; usually the address.
    pub login: String,
    pub imap: Server,
    pub smtp: Server,
    pub auth: Auth,
}

impl Account {
    /// The name shown in lists: the address.
    pub fn label(&self) -> &str {
        &self.address
    }
}

/// Well-known servers for an address's domain, and the OAuth2 provider it can sign in with.
pub struct Preset {
    pub imap: Server,
    pub smtp: Server,
    pub oauth: Option<Provider>,
    /// Whether the provider still takes a plain password (else only an app password or OAuth2).
    pub note: &'static str,
}

/// The servers of a well-known provider for `address`, if robotou knows its domain.
pub fn preset(address: &str) -> Option<Preset> {
    let domain = address.rsplit_once('@')?.1.trim().to_ascii_lowercase();
    let tls = |imap: &str, smtp: &str| {
        (
            Server::new(imap, 993, Security::Tls),
            Server::new(smtp, 465, Security::Tls),
        )
    };
    let (imap, smtp, oauth, note) = match domain.as_str() {
        "outlook.com" | "hotmail.com" | "live.com" | "msn.com" | "outlook.jp" | "hotmail.co.jp"
        | "live.jp" | "outlook.cn" => (
            Server::new("outlook.office365.com", 993, Security::Tls),
            Server::new("smtp-mail.outlook.com", 587, Security::StartTls),
            Some(Provider::Microsoft),
            "Microsoft sign-in only: passwords are refused",
        ),
        "icloud.com" | "me.com" | "mac.com" => (
            Server::new("imap.mail.me.com", 993, Security::Tls),
            Server::new("smtp.mail.me.com", 587, Security::StartTls),
            None,
            "app-specific password",
        ),
        "yahoo.com" | "yahoo.co.jp" | "ymail.com" => {
            let (i, s) = tls("imap.mail.yahoo.com", "smtp.mail.yahoo.com");
            (i, s, None, "app password")
        }
        "fastmail.com" | "fastmail.fm" => {
            let (i, s) = tls("imap.fastmail.com", "smtp.fastmail.com");
            (i, s, None, "app password")
        }
        "qq.com" | "foxmail.com" => {
            let (i, s) = tls("imap.qq.com", "smtp.qq.com");
            (i, s, None, "authorization code from QQ Mail settings")
        }
        "163.com" | "126.com" | "yeah.net" => {
            let (i, s) = tls(&format!("imap.{domain}"), &format!("smtp.{domain}"));
            (i, s, None, "authorization code from the mailbox settings")
        }
        "aliyun.com" => {
            let (i, s) = tls("imap.aliyun.com", "smtp.aliyun.com");
            (i, s, None, "password")
        }
        _ => return None,
    };
    Some(Preset {
        imap,
        smtp,
        oauth,
        note,
    })
}

/// No Gmail onboarding without a Google client registered for this application.
/// This does not affect sending to Gmail or loading existing accounts.
pub fn is_gmail_address(address: &str) -> bool {
    // The account form also accepts pasted "Name <address>" values.
    let address = address.trim();
    let address = address
        .strip_suffix('>')
        .and_then(|inner| inner.rsplit_once('<'))
        .map_or(address, |(_, mailbox)| mailbox);
    address.rsplit_once('@').is_some_and(|(_, domain)| {
        let domain = domain.trim().trim_end_matches('.');
        domain.eq_ignore_ascii_case("gmail.com") || domain.eq_ignore_ascii_case("googlemail.com")
    })
}

/// A guess for a domain robotou does not know: `imap.<domain>` over TLS and
/// `smtp.<domain>:465`.
pub fn guess(address: &str) -> Option<(Server, Server)> {
    let domain = address.rsplit_once('@')?.1.trim().to_ascii_lowercase();
    if is_gmail_address(address) || domain.is_empty() || !domain.contains('.') {
        return None;
    }
    Some((
        Server::new(&format!("imap.{domain}"), 993, Security::Tls),
        Server::new(&format!("smtp.{domain}"), 465, Security::Tls),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_know_the_big_providers_and_guess_the_rest() {
        let outlook = preset("Me@Outlook.com").unwrap();
        assert_eq!(outlook.oauth, Some(Provider::Microsoft));
        assert_eq!(outlook.smtp.security, Security::StartTls);
        for address in ["a@Gmail.com", "a@googlemail.com", "a@gmail.com."] {
            assert!(preset(address).is_none());
            assert!(guess(address).is_none());
        }
        assert!(guess("a@notgmail.com").is_some());
        assert!(is_gmail_address("Name <a@gmail.com>"));
        assert!(!is_gmail_address("Name <a@notgmail.com>"));
        assert!(!is_gmail_address("a@gmail.com>>"));
        assert!(!is_gmail_address("Name <a@googlemail.com>>"));
        assert_eq!(preset("a@163.com").unwrap().smtp.host, "smtp.163.com");
        assert!(preset("a@example.org").is_none());
        let (imap, smtp) = guess("a@example.org").unwrap();
        assert_eq!((imap.host.as_str(), smtp.port), ("imap.example.org", 465));
        assert!(guess("nobody").is_none());
    }

    #[test]
    fn secrets_are_not_in_debug_output() {
        let auth = Auth::Password {
            password: Zeroizing::new("hunter2".into()),
        };
        assert!(!format!("{auth:?}").contains("hunter2"));
    }
}
