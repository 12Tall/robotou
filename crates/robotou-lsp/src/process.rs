//! A started program for a language server or debug adapter: its pipes and how to stop it.
//! Programs are started by a robotou server, on this machine or a host, which brings the
//! [`Process`]; only tests start one as a [`Child`].

use std::io::{self, Read, Write};
#[cfg(any(test, feature = "testing"))]
use std::path::Path;
#[cfg(any(test, feature = "testing"))]
use std::process::Child;

/// How a started program is watched and stopped.
pub trait Process: Send {
    /// Whether it has ended.
    fn ended(&mut self) -> io::Result<bool>;
    /// Stops it now (and waits for it where that is possible).
    fn kill(&mut self);
}

#[cfg(any(test, feature = "testing"))]
impl Process for Child {
    fn ended(&mut self) -> io::Result<bool> {
        self.try_wait().map(|status| status.is_some())
    }

    fn kill(&mut self) {
        let _ = Child::kill(self);
        let _ = self.wait();
    }
}

/// A started program: what it writes, what it reads, its errors, and the program itself.
pub struct Started {
    pub stdout: Box<dyn Read + Send>,
    pub stdin: Box<dyn Write + Send>,
    pub stderr: Option<Box<dyn Read + Send>>,
    pub process: Box<dyn Process>,
}

/// Starts `argv` as a child in `cwd`, for tests (see [`crate::client::spawn_process`]).
#[cfg(any(test, feature = "testing"))]
pub fn start_local(argv: &[String], cwd: &Path) -> io::Result<Started> {
    let mut child = crate::client::spawn_process(argv, cwd)?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("no stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no stdout"))?;
    let stderr = child
        .stderr
        .take()
        .map(|e| Box::new(e) as Box<dyn Read + Send>);
    Ok(Started {
        stdout: Box::new(stdout),
        stdin: Box::new(stdin),
        stderr,
        process: Box::new(child),
    })
}
