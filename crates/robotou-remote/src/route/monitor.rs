//! Compare addresses of one existing SSH endpoint. An interface inventory
//! received over SSH can narrow the DNS set, never expand it.
use super::{workspace, OpenSsh, Workspace, POLICY};
use crate::address::Plan;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Measurement {
    key: PathBuf,
    scope: Option<Workspace>,
    at: Instant,
    pub current: IpAddr,
    pub candidate: IpAddr,
    pub current_ms: u64,
    pub candidate_ms: u64,
}

impl Measurement {
    pub fn significantly_faster(&self) -> bool {
        self.current_ms.saturating_sub(self.candidate_ms) >= 20
            && self.candidate_ms * 10 <= self.current_ms * 7
    }
}

fn eligible(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_unspecified()
                && !v4.is_link_local()
                && !v4.is_loopback()
                && !v4.is_multicast()
                && !v4.is_broadcast()
                && v4.octets()[0] != 0
        }
        IpAddr::V6(v6) => crate::address::usable(v6) || v6.is_unique_local(),
    }
}

fn candidates(current: IpAddr, inventory: &[IpAddr], dns: &[IpAddr]) -> Vec<IpAddr> {
    if !eligible(current) || !dns.contains(&current) {
        return Vec::new();
    }
    let mut allowed = Vec::new();
    for &ip in dns {
        if ip != current && eligible(ip) && inventory.contains(&ip) && !allowed.contains(&ip) {
            allowed.push(ip);
        }
    }
    allowed
}

fn elapsed(addr: SocketAddr) -> Option<u64> {
    let start = Instant::now();
    // A single TCP handshake on the original port, no SSH authentication.
    let _stream = TcpStream::connect_timeout(&addr, Duration::from_millis(900)).ok()?;
    Some(start.elapsed().as_millis().max(1) as u64)
}

impl OpenSsh {
    fn allow_comparison(&self, destination: &str) -> bool {
        let Some(cache) = &self.workspace_cache else {
            return false;
        };
        let root = cache.with_file_name("ssh-routes-v1");
        // Explicit bindings and the explicit system-only setting take precedence.
        matches!(root.join(POLICY).try_exists(), Ok(false))
            && workspace::effective(&root, self.workspace_route.as_ref(), destination)
                .is_ok_and(|names| names.is_empty())
    }

    pub fn compare_routes(
        &self,
        destination: &str,
        network: &crate::probe::Network,
        inventory: &[IpAddr],
        round: usize,
    ) -> Option<Measurement> {
        let current = network.ssh_address?;
        if !self.allow_comparison(destination)
            || !inventory.iter().any(|ip| *ip != current && eligible(*ip))
        {
            return None;
        }
        // Re-read effective OpenSSH options. Proxy, jump, explicit bind and
        // canonicalization settings make Plan decline direct connections.
        let plan = Plan::for_login(
            self,
            destination,
            Duration::from_secs(2),
            &AtomicBool::new(false),
        );
        let key = plan.cache?;
        let (name, port) = plan.endpoint?;
        let mut dns: Vec<_> = (name.as_str(), port)
            .to_socket_addrs()
            .ok()?
            .take(256)
            .map(|s| s.ip())
            .collect();
        // A learned IPv6 address may be in use while the configured target is
        // an IPv4 literal. Only the local login can attest to this current peer.
        if network.authenticated_peer == Some(current) {
            dns.push(current);
        }
        let mut others = candidates(current, inventory, &dns);
        if others.is_empty() {
            return None;
        }
        // Bound each round even when an endpoint has many DNS records.
        let count = others.len();
        others.rotate_left(((round / 3) * 4) % count);
        let current_ms = elapsed(SocketAddr::new(current, port))?;
        let (candidate_ms, candidate) = others
            .into_iter()
            .take(4)
            .filter_map(|ip| elapsed(SocketAddr::new(ip, port)).map(|ms| (ms, ip)))
            .min()?;
        Some(Measurement {
            key,
            scope: self.workspace_route.clone(),
            at: Instant::now(),
            current,
            candidate,
            current_ms,
            candidate_ms,
        })
    }

    pub fn prefer_route(&self, measurement: Option<Measurement>) {
        if let Ok(mut slot) = self.measured.lock() {
            *slot = measurement;
        }
    }

    pub(crate) fn measured_args(&self, plan: &Plan, destination: &str) -> Option<Vec<String>> {
        let m = self.measured.lock().ok()?.clone()?;
        let same_scope = match (&m.scope, &self.workspace_route) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same_folder(b),
            _ => false,
        };
        if m.at.elapsed() >= Duration::from_secs(660)
            || !same_scope
            || plan.cache.as_ref()? != &m.key
            || !self.allow_comparison(destination)
        {
            return None;
        }
        Some(plan.direct_args(self, m.candidate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faster_route_respects_expiry_identity_and_explicit_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let plan = Plan::parse(
            "hostname ssh.example\nport 2222\nuser dev\naddressfamily any",
            "dev",
            Some(&cache),
        )
        .unwrap();
        let ssh = OpenSsh {
            workspace_cache: Some(cache),
            ..Default::default()
        };
        let mut result = Measurement {
            key: plan.cache.clone().unwrap(),
            scope: None,
            at: Instant::now(),
            current: "192.0.2.1".parse().unwrap(),
            candidate: "192.0.2.2".parse().unwrap(),
            current_ms: 100,
            candidate_ms: 71,
        };
        assert!(!result.significantly_faster());
        result.current_ms = 30;
        result.candidate_ms = 11;
        assert!(!result.significantly_faster());
        result.candidate_ms = 10;
        assert!(result.significantly_faster());
        ssh.prefer_route(Some(result.clone()));
        let args = ssh.measured_args(&plan, "dev").unwrap();
        assert_eq!(args[0], "-4");
        assert!(args.iter().any(|s| s == "HostKeyAlias=[ssh.example]:2222"));
        assert!(args.iter().any(|s| s == "StrictHostKeyChecking=yes"));
        assert!(ssh.measured_args(&Plan::default(), "dev").is_none());
        let policy = tmp.path().join("ssh-routes-v1");
        std::fs::create_dir(&policy).unwrap();
        for names in [r#"["vpn0"]"#, "[]", "invalid"] {
            std::fs::write(policy.join(POLICY), names).unwrap();
            assert!(ssh.measured_args(&plan, "dev").is_none());
        }
        std::fs::remove_file(policy.join(POLICY)).unwrap();
        result.at -= Duration::from_secs(661);
        ssh.prefer_route(Some(result));
        assert!(ssh.measured_args(&plan, "dev").is_none());
    }

    #[test]
    fn inventory_cannot_add_destinations_or_redirect_a_proxied_host() {
        let primary = "192.0.2.1".parse().unwrap();
        let second = "192.0.2.2".parse().unwrap();
        let extra = "192.0.2.3".parse().unwrap();
        let mut list = vec![primary, second, second, extra];
        for ip in [
            "127.0.0.1",
            "169.254.1.1",
            "::1",
            "fe80::1",
            "224.0.0.1",
            "::ffff:127.0.0.1",
        ] {
            list.push(ip.parse().unwrap());
        }
        let mut dns = list.clone();
        dns.retain(|ip| *ip != extra);
        assert_eq!(candidates(primary, &list, &dns), [second]);
        assert!(candidates(extra, &list, &dns).is_empty());
        assert!(candidates(primary, &[primary], &dns).is_empty());
    }
}
