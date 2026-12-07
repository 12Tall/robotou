//! Local port forwarding (M7.5, M8-5f): a port on this machine that reaches a port on (or near)
//! the host through the host's robotou server, on the connection the workspace uses: robotou
//! listens here and each connection becomes a channel there. The local end is always bound to
//! the loopback address, never to every interface, so nothing on the network can use the
//! tunnel. A forward is refused when its local port is taken (reported, not fought over); once
//! up it stays up, and a connection to the host lost meanwhile is made again by the next
//! connection to the port.

use std::io::Read;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use robotou_core::t;

/// The loopback address every forward listens on.
pub const LOOPBACK: &str = "127.0.0.1";

/// One forwarding rule: local port → `host:remote` as the SSH host sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardRule {
    pub local: u16,
    /// Where the host connects to: `localhost` (the host itself) unless given.
    pub host: String,
    pub remote: u16,
}

impl ForwardRule {
    /// Reads `8080` (the same port on the host), `8080:3000` (local 8080 to the host's 3000) or
    /// `8080:db:5432` (local 8080 to `db:5432` as the host reaches it).
    pub fn parse(text: &str) -> Result<ForwardRule, String> {
        let text = text.trim();
        let port = |p: &str| {
            p.parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| t!("not a port: {port}", port = format!("{p:?}")))
        };
        let parts: Vec<&str> = text.split(':').collect();
        let rule = match parts.as_slice() {
            [p] => ForwardRule {
                local: port(p)?,
                host: "localhost".into(),
                remote: port(p)?,
            },
            [l, r] => ForwardRule {
                local: port(l)?,
                host: "localhost".into(),
                remote: port(r)?,
            },
            [l, h, r] => ForwardRule {
                local: port(l)?,
                host: h.to_string(),
                remote: port(r)?,
            },
            _ => {
                return Err(t!(
                    "not a forward: {text} (use 8080, 8080:3000 or 8080:db:5432)",
                    text = format!("{text:?}")
                ))
            }
        };
        let host_ok = !rule.host.is_empty()
            && rule
                .host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        if !host_ok {
            return Err(t!(
                "not a host name: {host}",
                host = format!("{:?}", rule.host)
            ));
        }
        Ok(rule)
    }

    /// `127.0.0.1:8080 → localhost:3000`.
    pub fn label(&self) -> String {
        format!("{LOOPBACK}:{} → {}:{}", self.local, self.host, self.remote)
    }
}

/// Whether nothing on this machine listens on the loopback port `port`.
pub fn local_port_free(port: u16) -> bool {
    TcpListener::bind((LOOPBACK, port)).is_ok()
}

/// Where a forward stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardState {
    /// Listening here: the port works.
    Up,
    /// Stopped, for this reason.
    Stopped(String),
}

impl ForwardState {
    pub fn label(&self) -> String {
        match self {
            ForwardState::Up => t!("up"),
            ForwardState::Stopped(why) => t!("stopped: {why}", why),
        }
    }
}

/// One forward: its listener here, carried through the host's server.
pub struct Forward {
    pub rule: ForwardRule,
    tunnel: Option<Tunnel>,
    state: ForwardState,
}

impl Forward {
    /// Forwards `rule` through the host's robotou server on `link`, unless the local port is
    /// taken.
    pub fn through_server(
        link: Arc<crate::HostLink>,
        rule: ForwardRule,
    ) -> Result<Forward, String> {
        let listener = TcpListener::bind((LOOPBACK, rule.local)).map_err(|_| {
            t!(
                "{address} is already in use on this machine",
                address = format!("{LOOPBACK}:{}", rule.local)
            )
        })?;
        Forward::on(listener, link, rule)
    }

    /// The same on `listener`, which has the rule's local port already.
    pub fn on(
        listener: TcpListener,
        link: Arc<crate::HostLink>,
        rule: ForwardRule,
    ) -> Result<Forward, String> {
        let tunnel = Tunnel::start(listener, link, rule.host.clone(), rule.remote)
            .map_err(|e| e.to_string())?;
        Ok(Forward {
            rule,
            tunnel: Some(tunnel),
            state: ForwardState::Up,
        })
    }

    /// What went wrong with the last connection through the server, if anything.
    pub fn last_error(&self) -> Option<String> {
        self.tunnel.as_ref().and_then(Tunnel::last_error)
    }

    pub fn state(&self) -> &ForwardState {
        &self.state
    }

    /// The shared server connection came back. The listener already uses it for every new local
    /// connection; only the obsolete diagnostic needs clearing.
    pub fn connection_ready(&mut self) {
        if let Some(tunnel) = &self.tunnel {
            tunnel.clear_error();
        }
    }

    /// Stops the forward.
    pub fn stop(&mut self) {
        if let Some(tunnel) = self.tunnel.take() {
            tunnel.stop();
        }
        self.state = ForwardState::Stopped("stopped".into());
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The listener of a forward through the host's server, and its accepting thread.
struct Tunnel {
    stop: Arc<std::sync::atomic::AtomicBool>,
    port: u16,
    last_error: Arc<Mutex<Option<String>>>,
}

impl Tunnel {
    fn start(
        listener: TcpListener,
        link: Arc<crate::HostLink>,
        host: String,
        port: u16,
    ) -> std::io::Result<Tunnel> {
        let local = listener.local_addr()?.port();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let last_error = Arc::new(Mutex::new(None));
        {
            let (stop, last_error) = (Arc::clone(&stop), Arc::clone(&last_error));
            thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    let Ok(stream) = stream else { continue };
                    let (link, host, last_error) =
                        (Arc::clone(&link), host.clone(), Arc::clone(&last_error));
                    thread::spawn(move || {
                        if let Err(e) = carry(stream, &link, &host, port) {
                            *last_error.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(e.to_string());
                        }
                    });
                }
            });
        }
        Ok(Tunnel {
            stop,
            port: local,
            last_error,
        })
    }

    fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn clear_error(&self) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Stops listening (connections already carried finish by themselves).
    fn stop(self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // Wakes the accepting thread, which then sees `stop`.
        let _ = std::net::TcpStream::connect((LOOPBACK, self.port));
    }
}

/// Carries one connection to the port through the server, both ways, until both have ended.
fn carry(
    stream: std::net::TcpStream,
    link: &crate::HostLink,
    host: &str,
    port: u16,
) -> std::io::Result<()> {
    use std::io::Write as _;
    // Opened twice does no harm: nothing has been sent over it yet.
    let channel = match link.with(|c| c.tcp(host, port)) {
        Ok(channel) => channel,
        Err(e) => {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return Err(e);
        }
    };
    let _ = stream.set_nodelay(true);
    let mut reader = stream.try_clone()?;
    let sender = channel.clone();
    let up = thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sender.send(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = sender.close();
    });
    let mut writer = stream;
    let mut writable = true;
    while let Ok(Some(robotou_server::ChannelEvent::Data(bytes))) = channel.recv() {
        // Once this side is gone the rest is read and dropped, so the host is not held.
        if writable && writer.write_all(&bytes).is_err() {
            writable = false;
        }
    }
    let _ = writer.shutdown(std::net::Shutdown::Write);
    let _ = up.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_parse_and_bad_ones_are_refused() {
        assert_eq!(
            ForwardRule::parse("8080").unwrap(),
            ForwardRule {
                local: 8080,
                host: "localhost".into(),
                remote: 8080
            }
        );
        assert_eq!(ForwardRule::parse("8080:3000").unwrap().remote, 3000);
        let db = ForwardRule::parse("15432:db.internal:5432").unwrap();
        assert_eq!(db.host, "db.internal");
        assert_eq!(db.label(), "127.0.0.1:15432 → db.internal:5432");
        for bad in [
            "",
            "0",
            "70000",
            "a",
            "1:2:3:4",
            "8080:-oProxy=x:22",
            "8080:a b:22",
        ] {
            assert!(ForwardRule::parse(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn a_port_in_use_here_is_reported_not_taken() {
        let taken = TcpListener::bind((LOOPBACK, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let link = Arc::new(crate::HostLink::new(|| {
            Err(std::io::Error::other("not dialled"))
        }));
        let rule = ForwardRule::parse(&port.to_string()).unwrap();
        let Err(why) = Forward::through_server(link, rule) else {
            panic!("a taken port was forwarded");
        };
        assert!(why.contains("already in use"), "{why}");
    }
}
