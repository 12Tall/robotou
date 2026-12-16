//! Project-host transport. One active document per view; the daemon owns the
//! document, never the first client. No local workspace or session file is opened.
use std::io;
use std::sync::Arc;
use std::time::Duration;

use robotou_core::t;
use robotou_remote::{server_files::Link, HostLink, OpenSsh};
use robotou_server::collab::{self, Version};

use super::{browser::Browser, peer, Document, Reply, Request};
use crate::{workspace_operand_with, WorkspaceOperand};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Status {
    pub generation: [u8; 16],
    pub device: String,
    pub labels: Vec<String>,
    pub dirty: bool,
    pub devices: usize,
    pub conflict: bool,
    pub stale_save: bool,
}

impl Status {
    pub(super) fn render_devices(&self, frame: &mut ratatui::Frame, at: &mut usize) {
        use ratatui::{
            layout::Rect,
            widgets::{Block, Clear, Paragraph},
        };
        let screen = frame.area();
        let width = 70.min(screen.width);
        let height = 14.min(screen.height);
        if width == 0 || height == 0 {
            return;
        }
        let area = Rect::new(
            screen.x + (screen.width - width) / 2,
            screen.y + (screen.height - height) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, area);
        let block = Block::bordered().title(t!("Recent devices · 30s · Esc"));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let rows = inner.height.saturating_sub(1) as usize;
        *at = (*at).min(self.labels.len().saturating_sub(rows));
        let mut lines = vec![t!("You: {device}", device = self.device)];
        if self.labels.is_empty() {
            lines.push(t!("Device names unavailable"));
        }
        for label in self.labels.iter().skip(*at).take(rows) {
            let mark = if label == &self.device { "*" } else { " " };
            lines.push(format!("{mark} {label}"));
        }
        frame.render_widget(Paragraph::new(lines.join("\n")), inner);
    }
}

fn connect(folder: &str) -> anyhow::Result<(Arc<HostLink>, String)> {
    match workspace_operand_with(folder, |_| false) {
        WorkspaceOperand::Remote { target, root } => {
            let ssh = OpenSsh::new(Default::default());
            let (link, caps) = robotou_remote::connection::link_once(&ssh, &target)?;
            let root = if caps.is_windows() {
                robotou_remote::server_files::host_root(&root)
            } else {
                root
            };
            Ok((link, root))
        }
        WorkspaceOperand::Local(root) => {
            let path = crate::workspaces::strip_verbatim(std::fs::canonicalize(root)?);
            let root = path
                .into_os_string()
                .into_string()
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            let place = robotou_server::Place::user()?;
            let exe = std::env::current_exe()?;
            // Never fall back to a private in-process server: closing this window
            // must not take another client's draft with it.
            let link = HostLink::new(move || {
                robotou_server::Client::connect_or_start(&place, &exe).map(Link::client)
            });
            Ok((Arc::new(link), root))
        }
    }
}

pub(super) fn transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NotConnected
            | io::ErrorKind::TimedOut
    )
}

// Retry only version-bound polls. Even a save without an edit is a write.
fn exchange(
    request: &collab::Request,
    mut send: impl FnMut() -> io::Result<collab::Snapshot>,
    mut wait: impl FnMut(Duration),
) -> io::Result<collab::Snapshot> {
    let mut result = send();
    if request.known.is_some() && request.edit.is_none() && !request.save {
        for delay in [250, 750, 1500] {
            if !result.as_ref().is_err_and(transient) {
                break;
            }
            wait(Duration::from_millis(delay));
            result = send();
        }
    }
    let snapshot = result?;
    // Missing text acknowledges exactly our revision, not an arbitrary newer one.
    let valid = match request.known {
        None => snapshot.text.is_some(),
        Some(v) if v.generation != snapshot.version.generation => false,
        Some(v) if snapshot.text.is_some() => {
            snapshot.version.epoch > v.epoch
                || (snapshot.conflict && snapshot.version.epoch == v.epoch)
        }
        Some(v) => {
            v.epoch.checked_add(u64::from(request.edit.is_some())) == Some(snapshot.version.epoch)
        }
    };
    if !valid
        || snapshot.labels.len() > 64
        || snapshot.labels.iter().any(|label| {
            label.len() > 64
                || label.is_empty()
                || !label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        })
        || snapshot
            .text
            .as_ref()
            .is_some_and(|s| s.len() > collab::MAX_TEXT || s.contains('\0'))
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(snapshot)
}

pub(crate) fn join(
    name: &str,
    folder: &str,
    path: String,
    device: Option<String>,
) -> anyhow::Result<()> {
    let (link, root) = connect(folder)?;
    let device = device.unwrap_or_else(|| robotou_core::capability::random_text(16));
    let browser = Browser::new(link.clone(), root.clone());
    peer::run(
        name,
        collab::MAX_TEXT,
        Some(browser),
        transport(link, root, path, device),
    )
}

pub(super) fn transport(
    link: Arc<HostLink>,
    root: String,
    path: String,
    device: String,
) -> impl FnMut(Request, bool) -> io::Result<(Reply, Option<Status>)> {
    let mut active = (1, path);
    let mut generation = None;
    move |req: Request, save| {
        let id = req.document.unwrap_or(active.0);
        let path = req.open.as_ref().unwrap_or(&active.1);
        let known = generation
            .zip(req.epoch)
            .map(|(generation, epoch)| Version { generation, epoch });
        // Never apply an edit, poll token or queued save to a new path.
        if req.open.is_some() {
            if known.is_some() || req.edit.is_some() || save || req.document.is_none() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
        } else if id != active.0 || generation.is_some() != known.is_some() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let request = collab::Request {
            root: root.clone(),
            session: req.session,
            path: path.clone(),
            device: device.clone(),
            known,
            edit: req.edit,
            save,
        };
        let snapshot = exchange(
            &request,
            || link.with_once(|client| client.collaborate(request.clone())),
            std::thread::sleep,
        )?;
        // Commit the new identity only after a complete, validated join.
        generation = Some(snapshot.version.generation);
        if let Some(open) = req.open {
            active = (id, open);
        }
        let status = Status {
            generation: snapshot.version.generation,
            device: device.clone(),
            labels: snapshot.labels,
            dirty: snapshot.dirty,
            devices: snapshot.devices,
            conflict: snapshot.conflict,
            stale_save: save && snapshot.text.is_some(),
        };
        let reply = Reply::View {
            documents: vec![Document {
                id,
                title: active.1.clone(),
            }],
            id,
            epoch: snapshot.version.epoch,
            text: snapshot.text,
        };
        Ok((reply, Some(status)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_polls_but_never_unacknowledged_edits_or_saves() {
        let version = Version {
            generation: [1; 16],
            epoch: 2,
        };
        let mut req = collab::Request {
            root: "/work".into(),
            session: "work".into(),
            path: "notes".into(),
            device: "desk".into(),
            known: Some(version),
            edit: None,
            save: false,
        };
        let mut snapshot = collab::Snapshot {
            version,
            text: None,
            dirty: true,
            conflict: false,
            devices: 2,
            labels: vec![],
        };
        let mut attempts = 0;
        let mut delays = Vec::new();
        let received = exchange(
            &req,
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(io::ErrorKind::ConnectionAborted.into())
                } else {
                    Ok(snapshot.clone())
                }
            },
            |delay| delays.push(delay),
        )
        .unwrap();
        assert_eq!(received, snapshot);
        assert_eq!(delays.len(), 2);
        assert!(delays[1] > delays[0]);
        for (edit, save) in [
            (None, true),
            (Some("draft".into()), false),
            (Some("new".into()), true),
        ] {
            req.edit = edit;
            req.save = save;
            assert!(exchange(
                &req,
                || Err(io::ErrorKind::TimedOut.into()),
                |_| panic!("replayed write")
            )
            .is_err());
        }
        snapshot.version.generation = [2; 16];
        assert!(exchange(&req, || Ok(snapshot.clone()), |_| unreachable!()).is_err());
        snapshot.version = Version {
            epoch: 4,
            ..version
        };
        assert!(exchange(&req, || Ok(snapshot.clone()), |_| unreachable!()).is_err());
    }
}
