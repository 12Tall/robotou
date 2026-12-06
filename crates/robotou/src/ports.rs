//! The ports popup (`ports`, Ctrl+Alt+P, ≡ → Ports…): the ports the connected host listens on
//! and the forwards running, in one list. Enter forwards a listed port to the same port here,
//! or stops a forward; typing filters, and a typed rule (`8080`, `8080:3000`,
//! `15432:db:5432`) is a row of its own.

use std::collections::BTreeMap;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_remote::forward::ForwardRule;
use robotou_remote::ConnectionState;

use crate::app::App;
use crate::modes::Mode;

/// How the host is asked which TCP ports it listens on: `ss`, else `netstat`, else `lsof`
/// (the BSDs).
const LISTENING: &str = "ss -ltnpH 2>/dev/null || netstat -ltnp 2>/dev/null || \
                         lsof -nP -iTCP -sTCP:LISTEN 2>/dev/null";

/// Asks the host, through its server, which ports it listens on: [`LISTENING`]'s output.
/// Replaced in tests.
pub type ListPorts = fn(&Arc<robotou_remote::HostLink>) -> std::io::Result<String>;

/// The real [`ListPorts`]: [`LISTENING`] run by `sh` on the host.
pub(crate) fn list_ports_on_server(
    link: &Arc<robotou_remote::HostLink>,
) -> std::io::Result<String> {
    let argv = ["sh", "-c", LISTENING].map(String::from);
    let ran = link.with(|c| c.run(&argv, "", &Default::default(), b"", Duration::from_secs(10)))?;
    Ok(String::from_utf8_lossy(&ran.stdout).into_owned())
}

/// A port the host listens on, and the program, when the host says (only the user's own).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listening {
    pub port: u16,
    pub program: String,
}

/// What Enter does on a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortAction {
    /// Forward this rule as typed (`8080`, `8080:3000`, …).
    Forward(String),
    /// Forward the host's port to the same port here, or the next free one when something here
    /// holds it: chosen when Enter is pressed, so a port taken since the list was made is not.
    ForwardPort(u16),
    /// Stop the forward from this local port.
    Stop(u16),
}

/// State of the ports popup.
#[derive(Debug, Default)]
pub struct PortsState {
    pub query: String,
    pub selected: usize,
    /// The host's listening ports, once they arrived.
    pub listening: Vec<Listening>,
    /// Why the listing failed, or that it is on its way.
    pub note: Option<String>,
    pending: Option<Receiver<Result<Vec<Listening>, String>>>,
}

impl PortsState {
    /// Takes the listing when it has arrived; true when something changed.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(t!("the listing stopped")),
        };
        self.pending = None;
        match result {
            Ok(ports) => {
                self.note = ports.is_empty().then(|| {
                    t!("the host listens on no TCP port (or ss/netstat/lsof are missing)")
                });
                self.listening = ports;
            }
            Err(why) => self.note = Some(t!("cannot list the host's ports: {why}", why)),
        }
        true
    }
}

/// The rows of the popup: the forwards running (⇄), the host's other listening ports, then a
/// typed rule; each with what Enter does. `forwards` are (rule, state label).
pub fn rows(state: &PortsState, forwards: &[(ForwardRule, String)]) -> Vec<(String, PortAction)> {
    let query = state.query.trim().to_lowercase();
    let mut rows = Vec::new();
    for (rule, status) in forwards {
        let program = state
            .listening
            .iter()
            .find(|l| rule.host == "localhost" && l.port == rule.remote)
            .map(|l| format!("  {}", l.program))
            .unwrap_or_default();
        rows.push((
            format!(
                "⇄ {}  {status}{program}  · {}",
                rule.label(),
                tr("Enter stops")
            ),
            PortAction::Stop(rule.local),
        ));
    }
    for l in &state.listening {
        let forwarded = forwards
            .iter()
            .any(|(r, _)| r.host == "localhost" && r.remote == l.port);
        if forwarded {
            continue;
        }
        let program = if l.program.is_empty() {
            String::new()
        } else {
            format!("  {}", l.program)
        };
        // The same port here, or the next free one when something here holds it (chosen again
        // on Enter).
        let local = free_here(l.port);
        rows.push((
            format!(
                "  {:<6}{program}  · {}",
                l.port,
                t!("Enter forwards to localhost:{local}", local)
            ),
            PortAction::ForwardPort(l.port),
        ));
    }
    let mut rows: Vec<_> = rows
        .into_iter()
        .filter(|(label, _)| label.to_lowercase().contains(&query))
        .collect();
    let typed = state.query.trim();
    if let Ok(rule) = ForwardRule::parse(typed) {
        let taken = forwards.iter().any(|(r, _)| r.local == rule.local);
        if !taken {
            rows.push((
                format!(
                    "+ {}  ({})",
                    t!("forward {rule}", rule = rule.label()),
                    tr("as typed")
                ),
                PortAction::Forward(typed.to_string()),
            ));
        }
    }
    rows
}

/// The first port from `port` up that nothing here listens on (127.0.0.1), else `port`. A
/// port below 1024 needs root here, so its search starts at `port + 10000` (22 → 10022).
fn free_here(port: u16) -> u16 {
    hold_here(port).0
}

/// The port [`free_here`] gives, with the listener that holds it, so nothing takes it before it is
/// used; no listener when none is free.
fn hold_here(port: u16) -> (u16, Option<std::net::TcpListener>) {
    let start = if port < 1024 { port + 10000 } else { port };
    (start..=start.saturating_add(100))
        .find_map(|p| {
            let listener = std::net::TcpListener::bind(("127.0.0.1", p)).ok()?;
            Some((p, Some(listener)))
        })
        .unwrap_or((start, None))
}

/// Reads the listening TCP ports out of `ss -ltnp`, `netstat -ltnp` or `lsof -iTCP` output:
/// one per port, in order, with the program when given.
pub fn parse_listening(text: &str) -> Vec<Listening> {
    let mut ports: BTreeMap<u16, String> = BTreeMap::new();
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        if !words.iter().any(|w| w.contains("LISTEN")) {
            continue;
        }
        // The local address is the first `address:port` (the peer's comes after it).
        let Some(port) = words.iter().find_map(|w| {
            let (_, port) = w.rsplit_once(':')?;
            port.parse::<u16>().ok().filter(|p| *p > 0)
        }) else {
            continue;
        };
        let program = if let Some(users) = line.find("((\"") {
            // ss: users:(("node",pid=12,fd=20))
            line[users + 3..]
                .split('"')
                .next()
                .unwrap_or("")
                .to_string()
        } else if words.first().is_some_and(|w| w.starts_with("tcp")) {
            // netstat: … LISTEN 1234/node, or `-` for others' programs
            words
                .last()
                .and_then(|w| w.split_once('/'))
                .map(|(_, name)| name.to_string())
                .unwrap_or_default()
        } else if words.last() == Some(&"(LISTEN)") {
            // lsof: the command comes first
            words.first().map(|w| w.to_string()).unwrap_or_default()
        } else {
            String::new()
        };
        let entry = ports.entry(port).or_default();
        if entry.is_empty() {
            *entry = program;
        }
    }
    ports
        .into_iter()
        .map(|(port, program)| Listening { port, program })
        .collect()
}

impl App {
    /// `ports`: opens the ports popup and asks the host for its listening ports.
    pub(crate) fn open_ports(&mut self) {
        let link = match self.remote.connection.as_ref() {
            Some(conn) if matches!(conn.state(), ConnectionState::Connected(_)) => conn.link(),
            _ => {
                return self.notify(t!(
                    "not connected to a host: ssh connect or remote open first"
                ));
            }
        };
        let Some(link) = link else {
            return self.notify(t!("no connection to the host's robotou server"));
        };
        let (tx, rx) = channel();
        let list = self.remote.list_ports;
        std::thread::spawn(move || {
            let result = list(&link)
                .map(|text| parse_listening(&text))
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
        });
        self.mode = Mode::Ports(PortsState {
            note: Some(t!("asking the host which ports it listens on…")),
            pending: Some(rx),
            ..PortsState::default()
        });
    }

    /// The forwards running: each rule and its state, for the popup.
    pub(crate) fn forward_rows(&self) -> Vec<(ForwardRule, String)> {
        self.remote
            .forwards
            .iter()
            .map(|f| (f.rule.clone(), f.state().label()))
            .collect()
    }

    /// Keys of the ports popup: type to filter (or a rule), arrows to move, Enter forwards or
    /// stops and the popup stays, Esc closes.
    pub fn handle_ports_key(&mut self, key: ratatui::crossterm::event::KeyEvent) {
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        let mut st = match std::mem::take(&mut self.mode) {
            Mode::Ports(state) => state,
            other => {
                self.mode = other;
                return;
            }
        };
        let list = rows(&st, &self.forward_rows());
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                if let Some((_, action)) = list.get(st.selected).cloned() {
                    let local = match &action {
                        PortAction::Forward(spec) => {
                            self.remote_forward(spec);
                            ForwardRule::parse(spec).ok().map(|r| r.local)
                        }
                        PortAction::ForwardPort(port) => {
                            let (local, listener) = hold_here(*port);
                            let rule = ForwardRule {
                                local,
                                host: "localhost".into(),
                                remote: *port,
                            };
                            self.forward_rule(rule, listener);
                            Some(local)
                        }
                        PortAction::Stop(port) => {
                            self.remote_unforward(&port.to_string());
                            None
                        }
                    };
                    st.query.clear();
                    // The highlight stays on what was acted on: the new forward (listed first),
                    // so a second Enter stops it again; after a stop, where it was.
                    let now = rows(&st, &self.forward_rows());
                    if let Some(at) = local.and_then(|local| {
                        now.iter().position(|(_, a)| *a == PortAction::Stop(local))
                    }) {
                        st.selected = at;
                    }
                }
            }
            KeyCode::Up => st.selected = st.selected.saturating_sub(1),
            KeyCode::Down => st.selected = (st.selected + 1).min(list.len().saturating_sub(1)),
            KeyCode::Backspace => {
                st.query.pop();
                st.selected = 0;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                st.query.clear();
                st.selected = 0;
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                st.query.push(c);
                st.selected = 0;
            }
            _ => {}
        }
        let count = rows(&st, &self.forward_rows()).len();
        st.selected = st.selected.min(count.saturating_sub(1));
        self.mode = Mode::Ports(st);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_port_chosen_stays_held_until_it_is_used() {
        let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let (local, listener) = hold_here(port);
        let listener = listener.expect("one of the next hundred is free");
        assert_ne!(local, port);
        assert_eq!(listener.local_addr().unwrap().port(), local);
        assert!(std::net::TcpListener::bind(("127.0.0.1", local)).is_err());
    }

    #[test]
    fn listening_ports_are_read_from_ss_netstat_and_lsof() {
        let ss = "LISTEN 0 4096 127.0.0.1:631 0.0.0.0:*\n\
                  LISTEN 0 511 *:3000 *:* users:((\"node\",pid=12,fd=20))\n\
                  LISTEN 0 511 [::]:3000 [::]:* users:((\"node\",pid=12,fd=21))\n";
        assert_eq!(
            parse_listening(ss),
            [
                Listening {
                    port: 631,
                    program: String::new()
                },
                Listening {
                    port: 3000,
                    program: "node".into()
                },
            ]
        );
        let netstat = "Active Internet connections (only servers)\n\
                       Proto Recv-Q Send-Q Local Address Foreign Address State PID/Program name\n\
                       tcp 0 0 0.0.0.0:22 0.0.0.0:* LISTEN -\n\
                       tcp6 0 0 :::8000 :::* LISTEN 77/python3\n";
        assert_eq!(
            parse_listening(netstat),
            [
                Listening {
                    port: 22,
                    program: String::new()
                },
                Listening {
                    port: 8000,
                    program: "python3".into()
                },
            ]
        );
        let lsof = "COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n\
                    node 12 me 20u IPv4 0x1 0t0 TCP *:5173 (LISTEN)\n";
        assert_eq!(
            parse_listening(lsof),
            [Listening {
                port: 5173,
                program: "node".into()
            }]
        );
    }

    #[test]
    fn rows_put_forwards_first_then_ports_then_a_typed_rule() {
        let state = PortsState {
            listening: vec![
                Listening {
                    port: 3000,
                    program: "node".into(),
                },
                Listening {
                    port: 5432,
                    program: String::new(),
                },
            ],
            ..PortsState::default()
        };
        let forwards = vec![(ForwardRule::parse("3000").unwrap(), "up".to_string())];
        let rows = rows(&state, &forwards);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(
            rows[0].0.starts_with("⇄ ") && rows[0].0.contains("node"),
            "{rows:?}"
        );
        assert_eq!(rows[0].1, PortAction::Stop(3000));
        assert_eq!(rows[1].1, PortAction::ForwardPort(5432));

        let typed = PortsState {
            query: "8080:3000".into(),
            ..state
        };
        let rows = super::rows(&typed, &forwards);
        assert_eq!(
            rows.last().unwrap().1,
            PortAction::Forward("8080:3000".into())
        );
        // Filtering by number keeps the matching port.
        let filtered = PortsState {
            query: "54".into(),
            listening: typed.listening.clone(),
            ..PortsState::default()
        };
        let rows = super::rows(&filtered, &[]);
        assert_eq!(rows[0].1, PortAction::ForwardPort(5432));
    }
}
