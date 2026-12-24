//! Project-host transport. One active document per view; the daemon owns the
//! document, never the first client. No local workspace or session file is opened.
use std::io;
use std::sync::Arc;
use std::time::Duration;

use robotou_core::t;
use robotou_remote::{server_files::Link, HostLink, OpenSsh};
use robotou_server::collab::{self, Tracking, Version};
use robotou_server::proto::CAN_COLLAB_RECEIPTS;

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
    pub resume_cursor: Option<usize>,
}

impl Status {
    pub(super) fn render_devices(&self, frame: &mut ratatui::Frame, at: &mut usize) {
        use ratatui::{
            layout::Rect,
            widgets::{Clear, Paragraph},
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
        let block = robotou_core::theme::window_block().title(t!("Recent devices · 30s · Esc"));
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
            let ssh = OpenSsh::new(Default::default()).for_workspaces();
            #[cfg(target_os = "linux")]
            let ssh = {
                let mut ssh = ssh;
                ssh.workspace_route = Some(robotou_remote::route::Workspace::new(
                    &target,
                    &target,
                    &crate::remote::host_folder(&root, "~"),
                ));
                ssh
            };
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

// Only the transport knows whether it reached the point of sending a write.
#[derive(Debug)]
pub(super) enum Recovery {
    NotSent,
    AwaitingReceipt,
}

impl Recovery {
    fn on_transient(self, error: io::Error) -> io::Error {
        if transient(&error) {
            io::Error::new(error.kind(), self)
        } else {
            error
        }
    }
}

impl std::fmt::Display for Recovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotSent => "collaboration write not sent",
            Self::AwaitingReceipt => "awaiting collaboration acknowledgement",
        })
    }
}
impl std::error::Error for Recovery {}

struct Pending {
    id: [u8; 16],
    version: Version,
    edited: bool,
}

fn confirm(
    pending: &Pending,
    request: &collab::Request,
    lookup: impl FnOnce(Tracking) -> io::Result<collab::Snapshot>,
) -> io::Result<collab::Snapshot> {
    if request.known != Some(pending.version) || request.edit.is_some() || request.save {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let reply = lookup(Tracking::Lookup(pending.id))
        .map_err(|error| Recovery::AwaitingReceipt.on_transient(error))?;
    // This is a delayed acknowledgement, never an arbitrary newer snapshot.
    if reply.text.is_some()
        || reply.version.generation != pending.version.generation
        || pending.version.epoch.checked_add(u64::from(pending.edited)) != Some(reply.version.epoch)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    validate_snapshot(reply)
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
    if !valid {
        return Err(io::ErrorKind::InvalidData.into());
    }
    validate_snapshot(snapshot)
}

fn validate_snapshot(snapshot: collab::Snapshot) -> io::Result<collab::Snapshot> {
    if snapshot.labels.len() > 64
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
    let (path, resume) = if path == "--resume" {
        let bookmark = match link.with(|c| c.collab_progress(&root, name)) {
            Ok(Some(progress)) => progress,
            Ok(None) => anyhow::bail!(t!(
                "No recent edit for this project and collaboration. Specify a relative file first."
            )),
            Err(e) if e.kind() == io::ErrorKind::Unsupported => anyhow::bail!(t!(
                "This host cannot resume edits. Specify a relative file or upgrade the host."
            )),
            Err(e) => return Err(e.into()),
        };
        (
            bookmark.path,
            bookmark.cursor.map(|at| (bookmark.version, at)),
        )
    } else {
        (path, None)
    };
    let browser = Browser::new(link.clone(), root.clone());
    peer::run(
        name,
        collab::MAX_TEXT,
        Some(browser),
        transport(link, root, path, device, resume),
    )
}

pub(super) fn transport(
    link: Arc<HostLink>,
    root: String,
    path: String,
    device: String,
    mut resume: Option<(Version, usize)>,
) -> impl FnMut(Request, bool) -> io::Result<(Reply, Option<Status>)> {
    let mut active = (1, path);
    let mut generation = None;
    let mut pending: Option<Pending> = None;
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
            cursor: req.cursor,
            save,
        };
        let snapshot = if let Some(previous) = &pending {
            let ack = confirm(previous, &request, |tracking| {
                let (client, _) = link.client()?;
                client.collaborate_tracked(request.clone(), tracking)
            })?;
            pending = None;
            ack
        } else {
            let result = exchange(
                &request,
                || {
                    // Acquire once. The write must not move to a second
                    // connection when its acknowledgement is lost.
                    let writing = request.edit.is_some() || save;
                    let (client, _) = link.client().map_err(|error| {
                        if writing {
                            Recovery::NotSent.on_transient(error)
                        } else {
                            error
                        }
                    })?;
                    if let Some(version) =
                        known.filter(|_| writing && client.can(CAN_COLLAB_RECEIPTS))
                    {
                        let mut id = [0; 16];
                        rand_core::RngCore::try_fill_bytes(&mut rand_core::OsRng, &mut id)
                            .map_err(|_| io::Error::other("cannot allocate write ID"))?;
                        pending = Some(Pending {
                            id,
                            version,
                            edited: request.edit.is_some(),
                        });
                        client.collaborate_tracked(request.clone(), Tracking::Apply(id))
                    } else {
                        client.collaborate(request.clone())
                    }
                },
                std::thread::sleep,
            );
            if let Err(error) = &result {
                if pending.is_some() && transient(error) {
                    return Err(io::Error::new(error.kind(), Recovery::AwaitingReceipt));
                }
            }
            pending = None;
            result?
        };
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
            // A newer edit or an external file replacement can win between
            // the read-only lookup and the join. Never move a live cursor.
            resume_cursor: resume
                .take()
                .filter(|(version, _)| *version == snapshot.version)
                .map(|(_, at)| at),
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
    fn confirmation_only_accepts_the_original_write_result() {
        let version = Version {
            generation: [1; 16],
            epoch: 7,
        };
        let mut pending = Pending {
            id: [3; 16],
            version,
            edited: false,
        };
        let mut req = collab::Request {
            root: "/work".into(),
            session: "work".into(),
            path: "notes".into(),
            device: "desk".into(),
            known: Some(version),
            cursor: None,
            edit: None,
            save: false,
        };
        let mut ack = collab::Snapshot {
            version,
            text: None,
            dirty: false,
            conflict: false,
            devices: 1,
            labels: vec![],
        };
        // Saving alone leaves the epoch unchanged.
        confirm(&pending, &req, |tracking| {
            assert_eq!(tracking, Tracking::Lookup(pending.id));
            Ok(ack.clone())
        })
        .unwrap();
        pending.edited = true;
        assert!(confirm(&pending, &req, |_| Ok(ack.clone())).is_err());
        ack.version.epoch += 1;
        confirm(&pending, &req, |_| Ok(ack.clone())).unwrap();
        ack.text = Some("unrelated".into());
        assert!(confirm(&pending, &req, |_| Ok(ack.clone())).is_err());
        ack.text = None;
        ack.version.generation = [2; 16];
        assert!(confirm(&pending, &req, |_| Ok(ack.clone())).is_err());
        req.save = true;
        assert!(confirm(&pending, &req, |_| unreachable!()).is_err());
        req.save = false;
        req.edit = Some("new".into());
        assert!(confirm(&pending, &req, |_| unreachable!()).is_err());
        req.edit = None;
        req.known = None;
        assert!(confirm(&pending, &req, |_| unreachable!()).is_err());
    }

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
            cursor: None,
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
