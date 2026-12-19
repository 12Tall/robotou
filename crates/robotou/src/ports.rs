//! The ports popup (`ports`, Ctrl+Alt+P, ≡ → Ports…): the ports the connected host listens on
//! and the forwards running, in one list. Enter on a listed port asks which port here it is
//! forwarded to, and on a forward stops it; typing filters, and a typed rule (`8080`, `8080:3000`,
//! `15432:db:5432`) is a row of its own.

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_remote::forward::{ForwardRule, LOOPBACK};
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
    /// Forward the host's port, after asking which port here to use.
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
    /// The port here is being chosen, in place of the list.
    pub choosing: Option<Choosing>,
}

impl PortsState {
    /// The popup while the port here for `rule` is chosen.
    #[cfg(test)]
    pub fn choosing(rule: ForwardRule) -> PortsState {
        PortsState {
            choosing: Some(Choosing::new(rule)),
            ..PortsState::default()
        }
    }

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
        rows.push((
            format!(
                "  {:<6}{program}  · {}",
                l.port,
                tr("Enter chooses the port here")
            ),
            PortAction::ForwardPort(l.port),
        ));
    }
    let mut rows: Vec<_> = rows
        .into_iter()
        .filter(|(label, _)| label.to_lowercase().contains(&query))
        .collect();
    rows.sort_by_key(|(label, _)| {
        !label
            .trim_start_matches(['⇄', ' '])
            .to_lowercase()
            .starts_with(&query)
    });
    rows.truncate(robotou_core::suggest::CANDIDATE_LIMIT);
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

/// The first ports from `port` up that nothing here listens on (127.0.0.1). A port below 1024 needs
/// root here, so its search starts at `port + 10000` (22 → 10022).
pub(crate) fn free_here(port: u16) -> Vec<u16> {
    let start = if port < 1024 { port + 10000 } else { port };
    (start..=start.saturating_add(100))
        .filter(|p| robotou_remote::forward::local_port_free(*p))
        .take(SUGGESTED)
        .collect()
}

/// How many free ports are offered.
const SUGGESTED: usize = 5;

/// Choosing the port here that a forward listens on.
#[derive(Debug)]
pub struct Choosing {
    /// The forward; its local port is the one asked for at first.
    rule: ForwardRule,
    /// The port as typed or picked.
    pub text: String,
    /// Nothing was typed yet: the first digit replaces the suggestion.
    untouched: bool,
    /// Free ports to pick from.
    free: Vec<u16>,
    /// Why the port entered last cannot be used.
    problem: Option<String>,
    #[cfg(all(test, unix))]
    held: Option<TcpListener>,
}

impl Choosing {
    pub fn new(rule: ForwardRule) -> Choosing {
        let free = free_here(rule.local);
        Choosing {
            text: free.first().unwrap_or(&rule.local).to_string(),
            rule,
            untouched: true,
            free,
            problem: None,
            #[cfg(all(test, unix))]
            held: None,
        }
    }

    /// Uses this already-held listener when its port is entered (parallel tests).
    #[cfg(all(test, unix))]
    pub fn use_listener(&mut self, listener: TcpListener) {
        self.held = Some(listener);
    }

    pub fn title(&self) -> String {
        let target = format!("{}:{}", self.rule.host, self.rule.remote);
        t!("Port on this machine for the host's {target}", target)
    }

    /// The free ports, then what is wrong with the one entered.
    pub fn rows(&self) -> Vec<String> {
        let mut rows: Vec<String> = self
            .free
            .iter()
            .map(|port| format!("  {port:<6} · {}", tr("free")))
            .collect();
        if let Some(problem) = &self.problem {
            rows.push(String::new());
            rows.push(format!("  {problem}"));
        }
        rows
    }

    /// The row of the port in the input; past the rows when it is none of them.
    pub fn selected(&self) -> usize {
        self.free
            .iter()
            .position(|port| port.to_string() == self.text)
            .unwrap_or(self.rows().len())
    }

    pub fn set_selected(&mut self, selected: usize) {
        if let Some(port) = self.free.get(selected) {
            self.text = port.to_string();
            self.untouched = false;
        }
    }

    /// Picks the free port `delta` rows on from the one in the input.
    fn step(&mut self, delta: isize) {
        let Some(last) = self.free.len().checked_sub(1) else {
            return;
        };
        let at = self.selected();
        let next = if at > last {
            0
        } else {
            at.saturating_add_signed(delta).min(last)
        };
        self.text = self.free[next].to_string();
        self.untouched = true;
        self.problem = None;
    }

    /// Takes a listener for `port`, including one a test already holds against another process.
    fn listener(&mut self, port: u16) -> Result<TcpListener, String> {
        #[cfg(all(test, unix))]
        if let Some(listener) = self.held.take() {
            if listener
                .local_addr()
                .is_ok_and(|address| address.port() == port)
            {
                return Ok(listener);
            }
        }
        hold(port)
    }

    /// The forward with the port entered, and the listener that holds the port, so nothing takes
    /// it before it is used. Says why when the port cannot be had.
    fn take(&mut self) -> Option<(ForwardRule, TcpListener)> {
        let held = match self.text.parse::<u16>() {
            Ok(port) if port > 0 => self.listener(port).map(|listener| (port, listener)),
            _ => Err(t!("not a port: {port}", port = format!("{:?}", self.text))),
        };
        match held {
            Ok((local, listener)) => {
                let rule = ForwardRule {
                    local,
                    ..self.rule.clone()
                };
                Some((rule, listener))
            }
            Err(why) => {
                self.problem = Some(why);
                self.free = free_here(self.rule.local);
                self.untouched = true;
                None
            }
        }
    }
}

/// Listens on the loopback port `port`, or says why that cannot be.
fn hold(port: u16) -> Result<TcpListener, String> {
    TcpListener::bind((LOOPBACK, port)).map_err(|e| {
        let address = format!("{LOOPBACK}:{port}");
        match e.kind() {
            std::io::ErrorKind::AddrInUse => {
                t!("{address} is already in use on this machine", address)
            }
            _ => format!("{address}: {e}"),
        }
    })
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
        self.overlay_scrollbar_content.changed();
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

    /// Keys while the port here is chosen: type it or pick a free one, Enter forwards, Esc goes
    /// back to the list.
    fn handle_choosing_key(
        &mut self,
        st: &mut PortsState,
        key: ratatui::crossterm::event::KeyEvent,
    ) {
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        let Some(mut choosing) = st.choosing.take() else {
            return;
        };
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => return self.forward_chosen(st, choosing),
            KeyCode::Up => choosing.step(-1),
            KeyCode::Down => choosing.step(1),
            KeyCode::Tab => choosing.set_selected(choosing.selected()),
            KeyCode::Backspace => {
                choosing.text.pop();
                choosing.untouched = false;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                choosing.text.clear();
            }
            KeyCode::Char(c) if c.is_ascii_digit() => {
                if std::mem::take(&mut choosing.untouched) {
                    choosing.text.clear();
                }
                if choosing.text.len() < 5 {
                    choosing.text.push(c);
                }
                choosing.problem = None;
            }
            _ => {}
        }
        st.choosing = Some(choosing);
    }

    /// Forwards to the port chosen and goes back to the list, or goes on asking.
    fn forward_chosen(&mut self, st: &mut PortsState, mut choosing: Choosing) {
        let Some((rule, listener)) = choosing.take() else {
            st.choosing = Some(choosing);
            return;
        };
        let local = rule.local;
        self.forward_rule(rule, Some(listener));
        st.query.clear();
        // The highlight goes to the new forward, so a second Enter stops it again.
        let now = rows(st, &self.forward_rows());
        if let Some(at) = now.iter().position(|(_, a)| *a == PortAction::Stop(local)) {
            st.selected = at;
        }
    }

    /// Keys of the ports popup: type to filter (or a rule), arrows to move, Enter forwards or
    /// stops and the popup stays, Esc closes.
    pub fn handle_ports_key(&mut self, key: ratatui::crossterm::event::KeyEvent) {
        let key = robotou_core::suggest::form_key(key);
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        let mut st = match std::mem::take(&mut self.mode) {
            Mode::Ports(state) => state,
            other => {
                self.mode = other;
                return;
            }
        };
        if st.choosing.is_some() {
            self.handle_choosing_key(&mut st, key);
            self.mode = Mode::Ports(st);
            return;
        }
        let list = rows(&st, &self.forward_rows());
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Tab => {
                if let Some((_, action)) = list.get(st.selected) {
                    st.query = match action {
                        PortAction::Forward(rule) => rule.clone(),
                        PortAction::ForwardPort(port) | PortAction::Stop(port) => port.to_string(),
                    };
                    st.selected = 0;
                }
            }
            KeyCode::Enter => {
                if let Some((_, action)) = list.get(st.selected).cloned() {
                    match action {
                        PortAction::Forward(spec) => {
                            if let Ok(rule) = ForwardRule::parse(&spec) {
                                // As typed, or asked again when that port cannot be had.
                                let mut choosing = Choosing::new(rule);
                                choosing.text = choosing.rule.local.to_string();
                                self.forward_chosen(&mut st, choosing);
                            }
                        }
                        PortAction::ForwardPort(port) => {
                            st.choosing = Some(Choosing::new(ForwardRule {
                                local: port,
                                host: "localhost".into(),
                                remote: port,
                            }));
                        }
                        PortAction::Stop(port) => {
                            self.remote_unforward(&port.to_string());
                            st.query.clear();
                        }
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
    fn a_port_in_use_is_refused_and_a_free_one_is_held() {
        let taken = TcpListener::bind((LOOPBACK, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let mut choosing = Choosing::new(ForwardRule::parse(&port.to_string()).unwrap());
        assert!(!choosing.free.contains(&port), "{choosing:?}");
        assert_eq!(choosing.text, choosing.free[0].to_string());

        choosing.text = port.to_string();
        assert!(choosing.take().is_none());
        assert!(choosing.rows().last().unwrap().contains("already in use"));
        for bad in ["", "0", "70000"] {
            choosing.text = bad.into();
            assert!(choosing.take().is_none(), "{bad:?}");
            assert!(choosing.rows().last().unwrap().contains("not a port"));
        }

        // Another test may take a free one meanwhile: any of them will do.
        choosing.step(1);
        let (rule, listener) = (0..SUGGESTED)
            .find_map(|_| {
                let taken = choosing.take();
                choosing.step(1);
                taken
            })
            .expect("one of them is free");
        assert_eq!(rule.remote, port);
        assert_eq!(listener.local_addr().unwrap().port(), rule.local);
        assert!(hold(rule.local).is_err());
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
