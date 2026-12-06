//! A started program for a language server or debug adapter: its pipes and how to stop it.
//! A program on this machine is a [`Child`]; one on a host (through robotou's server) brings
//! its own [`Process`].

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::Child;

/// How a started program is watched and stopped.
pub trait Process: Send {
    /// Whether it has ended.
    fn ended(&mut self) -> io::Result<bool>;
    /// Stops it now (and waits for it where that is possible).
    fn kill(&mut self);
}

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

/// Starts `argv` on this machine in `cwd` (see [`crate::client::spawn_process`]).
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
