//! Folder completion on a host for `remote open <host> <folder>`: the folders are listed over
//! SFTP on a worker thread, one folder at a time as it is typed, so the command line never waits
//! on the network. The session ends when the command line closes.

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};

/// Lists the folders inside a folder on one host: their names, without `/`. The folder is as
/// typed, ending in `/` (or empty for the home folder); `~/…` and relative folders are in the
/// home folder.
pub type DirLister = Box<dyn FnMut(&str) -> Result<Vec<String>, String> + Send>;

/// Starts a [`DirLister`] for a destination, reached with the given `ssh`.
pub type OpenDirLister = fn(&robotou_remote::OpenSsh, &str) -> DirLister;

/// Listings of one host's folders: those that arrived, and those asked for.
pub struct RemoteDirs {
    destination: String,
    requests: Sender<String>,
    answers: Receiver<(String, Vec<String>)>,
    /// Folder as typed → its folders; `None` while on its way.
    listed: HashMap<String, Option<Vec<String>>>,
}

impl RemoteDirs {
    /// Starts the worker for `destination`, which lists with `lister`.
    pub fn start(destination: &str, mut lister: DirLister) -> RemoteDirs {
        let (requests, asked) = channel::<String>();
        let (reply, answers) = channel();
        std::thread::spawn(move || {
            for dir in asked {
                // A folder that cannot be listed completes to nothing.
                let names = lister(&dir).unwrap_or_default();
                if reply.send((dir, names)).is_err() {
                    break;
                }
            }
        });
        RemoteDirs {
            destination: destination.to_string(),
            requests,
            answers,
            listed: HashMap::new(),
        }
    }

    pub fn destination(&self) -> &str {
        &self.destination
    }

    /// The folders in `dir` if they have arrived; asks for them the first time.
    pub fn folders(&mut self, dir: &str) -> Option<&[String]> {
        if !self.listed.contains_key(dir) {
            self.listed.insert(dir.to_string(), None);
            let _ = self.requests.send(dir.to_string());
        }
        self.listed.get(dir)?.as_deref()
    }

    /// Takes the listings that arrived. Returns true when one did.
    pub fn poll(&mut self) -> bool {
        let mut arrived = false;
        loop {
            match self.answers.try_recv() {
                Ok((dir, names)) => {
                    self.listed.insert(dir, Some(names));
                    arrived = true;
                }
                Err(TryRecvError::Empty) => return arrived,
                Err(TryRecvError::Disconnected) => {
                    // The worker is gone: what is still asked for will not come.
                    for names in self.listed.values_mut().filter(|n| n.is_none()) {
                        *names = Some(Vec::new());
                        arrived = true;
                    }
                    return arrived;
                }
            }
        }
    }
}

/// The completions of `typed` (a folder on the host being typed) from the folders of the folder
/// it is in, or `None` while that folder's listing is on its way.
pub fn complete(dirs: &mut RemoteDirs, typed: &str, limit: usize) -> Option<Vec<String>> {
    let typed = typed.trim_matches('"');
    if typed == "~" {
        return Some(vec!["~/".into()]);
    }
    let (dir, prefix) = match typed.rfind('/') {
        Some(i) => (&typed[..=i], &typed[i + 1..]),
        None => ("", typed),
    };
    let show_hidden = prefix.starts_with('.');
    let mut names: Vec<&String> = dirs
        .folders(dir)?
        .iter()
        .filter(|n| n.starts_with(prefix) && (show_hidden || !n.starts_with('.')))
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    Some(
        names
            .into_iter()
            .take(limit)
            .map(|n| format!("{dir}{n}/"))
            .collect(),
    )
}

/// The real lister: one SFTP session to `destination`, started at the first listing.
pub fn open_over_sftp(ssh: &robotou_remote::OpenSsh, destination: &str) -> DirLister {
    let ssh = ssh.clone();
    let destination = destination.to_string();
    let mut session: Option<(robotou_remote::Sftp, String)> = None;
    Box::new(move |dir: &str| {
        if session.is_none() {
            let command = ssh.sftp_command(&destination).map_err(|e| e.to_string())?;
            let mut sftp = robotou_remote::Sftp::spawn(command).map_err(|e| e.to_string())?;
            let home = sftp.client().realpath(".").map_err(|e| e.to_string())?;
            session = Some((sftp, home));
        }
        let (sftp, home) = session.as_mut().expect("just started");
        let path = crate::remote::host_folder(dir, home);
        let entries = sftp.client().read_dir(&path).map_err(|e| e.to_string())?;
        let mut names = Vec::new();
        for entry in entries {
            let is_dir = entry.attrs.is_dir()
                || (entry.attrs.is_symlink()
                    && sftp
                        .client()
                        .stat(&format!("{}/{}", path.trim_end_matches('/'), entry.name))
                        .is_ok_and(|a| a.is_dir()));
            if is_dir {
                names.push(entry.name);
            }
        }
        Ok(names)
    })
}
