//! An older server (protocol version 1, robotou before M8) still running at a place: robotou
//! speaks just enough of version 1 to count its sessions and stop it. One without sessions is
//! replaced by the new one; one with sessions is left alone until the user ends them
//! (`robotou server stop`).

use std::io;
use std::time::{Duration, Instant};

use robotou_core::t;
use serde_json::{json, Value};

use crate::place::Place;
use crate::proto::{read_frame, write_frame, Frame, Kind, Welcome};

/// The version this module speaks.
const OLD: u32 = 1;

/// A version 1 connection: the frames are the same for the handshake and requests.
struct Old {
    stream: interprocess::local_socket::Stream,
}

impl Old {
    fn connect(place: &Place) -> io::Result<Old> {
        use interprocess::local_socket::traits::Stream as _;
        let stream = place.connect()?;
        let _ = stream.set_recv_timeout(Some(Duration::from_secs(10)));
        let token = place.read_token().unwrap_or_default();
        write_frame(
            &mut &stream,
            &Frame::json(Kind::Hello, &json!({ "version": OLD, "token": token })),
        )?;
        let welcome: Welcome = match read_frame(&mut &stream)? {
            Some(frame) if frame.kind == Kind::Welcome => frame.parse()?,
            _ => return Err(io::Error::other("the server did not answer")),
        };
        if let Some(error) = welcome.error {
            return Err(io::Error::other(format!("the server refused: {error}")));
        }
        Ok(Old { stream })
    }

    fn request(&mut self, op: &str) -> io::Result<Value> {
        write_frame(
            &mut &self.stream,
            &Frame::json(Kind::Request, &json!({ "id": 1, "op": op })),
        )?;
        loop {
            let frame = read_frame(&mut &self.stream)?
                .ok_or_else(|| io::Error::other("the server went"))?;
            if frame.kind != Kind::Reply {
                continue;
            }
            let reply: Value = frame.parse()?;
            if let Some(error) = reply.get("error") {
                return Err(io::Error::other(error["message"].to_string()));
            }
            return Ok(reply.get("ok").cloned().unwrap_or(Value::Null));
        }
    }
}

/// How many sessions the older server at `place` keeps.
pub fn sessions(place: &Place) -> io::Result<usize> {
    let list = Old::connect(place)?.request("list")?;
    Ok(list.as_array().map_or(0, Vec::len))
}

/// Stops the older server at `place` (its sessions end) and waits for it to let go of the place.
pub fn stop(place: &Place) -> io::Result<()> {
    Old::connect(place)?.request("stop")?;
    let since = Instant::now();
    while crate::daemon::holds(place) {
        if since.elapsed() > Duration::from_secs(10) {
            return Err(io::Error::other("the older server did not stop"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Makes way for a new server: stops the older one at `place` when it keeps no sessions, and
/// otherwise says how to end them.
pub fn replace(place: &Place) -> io::Result<()> {
    let n = sessions(place)?;
    if n > 0 {
        return Err(io::Error::other(t!(
            "an older robotou server runs here with {n} sessions; `robotou server stop` ends them",
            n
        )));
    }
    stop(place)
}
