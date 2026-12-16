//! Project-host transport. One named document per view; the daemon owns the
//! document, never the first client. No local workspace or session file is opened.
use std::io;
use std::sync::Arc;
use std::time::Duration;

use robotou_remote::{server_files::Link, HostLink, OpenSsh};
use robotou_server::collab::{self, Version};

use super::{peer, Document, Reply, Request};
use crate::{workspace_operand_with, WorkspaceOperand};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Status {
    pub dirty: bool,
    pub devices: usize,
    pub conflict: bool,
    pub stale_save: bool,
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

// Retry only version-bound polls. Even a save without an edit is a write.
fn exchange(
    request: &collab::Request,
    mut send: impl FnMut() -> io::Result<collab::Snapshot>,
    mut wait: impl FnMut(Duration),
) -> io::Result<collab::Snapshot> {
    let mut result = send();
    if request.known.is_some() && request.edit.is_none() && !request.save {
        for delay in [250, 750, 1500] {
            if !result.as_ref().is_err_and(|e| {
                matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::NotConnected
                        | io::ErrorKind::TimedOut
                )
            }) {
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
    let mut generation = None;
    peer::run(name, collab::MAX_TEXT, move |req: Request, save| {
        let known = generation
            .zip(req.epoch)
            .map(|(generation, epoch)| Version { generation, epoch });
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
        generation = Some(snapshot.version.generation);
        let status = Status {
            dirty: snapshot.dirty,
            devices: snapshot.devices,
            conflict: snapshot.conflict,
            stale_save: save && snapshot.text.is_some(),
        };
        let reply = Reply::View {
            documents: vec![Document {
                id: 1,
                title: path.clone(),
            }],
            id: 1,
            epoch: snapshot.version.epoch,
            text: snapshot.text,
        };
        Ok((reply, Some(status)))
    })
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
