//! `robotou server stdio`: a connection to the server over this process's standard input and
//! output, for `ssh -T host -- robotou server stdio`. It starts the server when needed, puts
//! the server's token into the client's `Hello` (the user is already the host's user, through
//! SSH), then copies bytes both ways until either side ends.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;

use crate::client::Client;
use crate::place::Place;
use crate::proto::{read_frame, write_frame, Frame, Hello, Kind};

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
    // Running, and of this version (an older one without sessions is replaced here).
    drop(Client::connect_or_start(place, exe)?);
    let stream = Arc::new(place.connect()?);
    hello.token = place.read_token().unwrap_or_default();
    write_frame(&mut &*stream, &Frame::json(Kind::Hello, &hello))?;
    {
        let stream = Arc::clone(&stream);
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match input.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if (&*stream).write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                }
            }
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
