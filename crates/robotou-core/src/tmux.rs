//! robotou's tmux sessions as `tmux list-sessions` describes them: one format and one reader for
//! the shells kept here and the terminals on a host, and what the Sessions tab shows of them.

/// The `-F` format of `tmux list-sessions` that [`parse_list`] reads: clients, last activity
/// (seconds since the epoch), the program in front, the name, and the folder last (a folder may
/// hold a tab; a session name of robotou's does not).
pub const LIST_FORMAT: &str = "#{session_attached}\t#{session_activity}\t#{pane_current_command}\t#{session_name}\t#{pane_current_path}";

/// One tmux session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TmuxSession {
    pub name: String,
    /// Terminals showing it now.
    pub clients: u32,
    /// When something last happened in it, in seconds since the epoch (the clock where it runs).
    pub activity: u64,
    /// The program in front (`bash`, `vim`, `cargo`).
    pub command: String,
    /// The folder its shell is in.
    pub dir: String,
}

/// The sessions in `tmux list-sessions -F LIST_FORMAT` output; other lines are skipped.
pub fn parse_list(text: &str) -> Vec<TmuxSession> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(5, '\t');
            let clients = parts.next()?.trim().parse().ok()?;
            let activity = parts.next()?.trim().parse().unwrap_or(0);
            let command = parts.next()?.to_string();
            let name = parts.next()?.to_string();
            let dir = parts.next()?.to_string();
            Some(TmuxSession {
                name,
                clients,
                activity,
                command,
                dir,
            })
        })
        .collect()
}

/// Where a session runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPlace {
    /// On this machine: a kept shell (`tmux -L robotou`).
    Local,
    /// On the remote workspace's host.
    Host,
}

impl SessionPlace {
    /// The word commands take for it.
    pub fn word(self) -> &'static str {
        match self {
            SessionPlace::Local => "local",
            SessionPlace::Host => "host",
        }
    }
}

/// A row of the Sessions tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub place: SessionPlace,
    pub session: TmuxSession,
    /// The terminal sub-tab of this robotou that shows it, if one does.
    pub shown_here: Option<String>,
    /// Seconds since something happened in it.
    pub idle: u64,
    /// A host session under the name robotou gave terminals before each folder had its own: it
    /// is reattached by nothing now.
    pub old: bool,
}

impl SessionRow {
    /// Terminals other than this robotou's that show it.
    pub fn elsewhere(&self) -> u32 {
        self.session
            .clients
            .saturating_sub(u32::from(self.shown_here.is_some()))
    }
}

/// What the Sessions tab shows: the workspace's sessions here and on its host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionsView {
    /// `This machine · ~/project`.
    pub local_heading: String,
    /// Why there is nothing to list here (no tmux), or that the list is on its way.
    pub local_note: Option<String>,
    /// `On the host · dev:/home/deb/p`, in a remote workspace.
    pub host_heading: Option<String>,
    pub host_note: Option<String>,
    pub rows: Vec<SessionRow>,
}

/// A duration for a person: `12s`, `5m`, `3h`, `2d`.
pub fn short_duration(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_read_with_tabs_in_folders_and_odd_lines_skipped() {
        let text = "1\t1700000000\tbash\trobotou-ab12cd34-1\t/home/me/p\n\
                    no server running on /tmp/tmux-1000/robotou\n\
                    0\t1700000100\tvim\trobotou-dev-p-0011aabb-2\t/srv/a\tb\n";
        let list = parse_list(text);
        assert_eq!(list.len(), 2, "{list:?}");
        assert_eq!(
            list[0],
            TmuxSession {
                name: "robotou-ab12cd34-1".into(),
                clients: 1,
                activity: 1_700_000_000,
                command: "bash".into(),
                dir: "/home/me/p".into(),
            }
        );
        assert_eq!(list[1].dir, "/srv/a\tb");
        assert_eq!(list[1].clients, 0);
    }

    #[test]
    fn durations_are_short() {
        assert_eq!(short_duration(5), "5s");
        assert_eq!(short_duration(125), "2m");
        assert_eq!(short_duration(7300), "2h");
        assert_eq!(short_duration(200_000), "2d");
    }

    #[test]
    fn others_are_the_clients_beyond_this_robotou() {
        let mut row = SessionRow {
            place: SessionPlace::Host,
            session: TmuxSession {
                clients: 2,
                ..TmuxSession::default()
            },
            shown_here: Some("dev (remote)".into()),
            idle: 0,
            old: false,
        };
        assert_eq!(row.elsewhere(), 1);
        row.shown_here = None;
        assert_eq!(row.elsewhere(), 2);
    }
}
