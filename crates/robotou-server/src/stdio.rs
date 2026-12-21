//! `robotou server stdio`: a connection to the server over this process's standard input and
//! output, for `ssh -T host -- robotou server stdio`. It starts the server when needed, puts
//! the server's token into the client's `Hello` (the user is already the host's user, through
//! SSH), then copies bytes both ways until either side ends.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;

use crate::client::{self, Client};
use crate::place::Place;
use crate::proto::{read_frame, write_frame, Frame, Hello, Kind, Op, Request};

/// Keep using a compatible daemon so its terminals, drafts and jobs remain reachable.
/// An incompatible daemon may still own work. Use the existing sibling convention
/// and keep routing to that sibling even if the original daemon has since drained.
pub(crate) fn workspace_place(main: &Place) -> io::Result<Place> {
    let beside = main.protocol_sibling();
    if crate::daemon::holds(&beside) {
        return Ok(beside);
    }
    match Client::connect(main) {
        Ok(_) => Ok(main.clone()),
        Err(e) if client::no_server(&e) => Ok(main.clone()),
        Err(e) if client::other_version(&e).is_some() => Ok(beside),
        Err(e) => Err(e),
    }
}

/// Joins `input`/`output` to the server at `place` (started from `exe` if needed). Returns when
/// the server ends the connection; the copy from `input` may still be waiting then.
pub fn relay(
    place: &Place,
    exe: &Path,
    mut input: impl Read + Send + 'static,
    mut output: impl Write,
) -> io::Result<()> {
    let first = read_frame(&mut input)?.ok_or_else(|| io::Error::other("no hello"))?;
    if first.kind != Kind::Hello {
        return Err(io::Error::other("expected hello"));
    }
    let mut hello: Hello = first.parse()?;
    let place = workspace_place(place)?;
    // A competing relay may have acquired the place lock before binding the socket.
    // Wait for that listener and keep a client guard until our stream is connected.
    // Never invoke legacy replacement here, even if another build wins the start race.
    let guard = client::start_and_connect(&place, || client::start(&place, exe))?;
    let stream = Arc::new(place.connect()?);
    drop(guard);
    hello.token = place.read_token().unwrap_or_default();
    write_frame(&mut &*stream, &Frame::json(Kind::Hello, &hello))?;
    {
        let stream = Arc::clone(&stream);
        std::thread::spawn(move || {
            // Whole frames only: a cut in the middle of one must not reach the server as data.
            while let Ok(Some(frame)) = read_frame(&mut input) {
                if write_frame(&mut &*stream, &frame).is_err() {
                    return;
                }
            }
            // The input ended, maybe without a goodbye. Said here, the server closes the
            // connection, which ends the copy below (a named pipe cannot be closed one way).
            let bye = Request { id: 0, op: Op::Bye };
            let _ = write_frame(&mut &*stream, &Frame::json(Kind::Request, &bye));
        });
    }
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match (&*stream).read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                output.write_all(&buf[..n])?;
                output.flush()?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}
