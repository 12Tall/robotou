//! Multiplex terminal endpoints alongside the manager's own channels. Only
//! channel numbers are local to a connection. Never retry input or requests.
use super::*;
use crate::proto::{CAN_TERMINAL_KEEPER, CAN_TERMINAL_MANAGER};
use std::collections::HashSet;

fn session(op: &Op) -> Option<&str> {
    match op {
        Op::Attach { name, .. }
        | Op::Resume { name, .. }
        | Op::SetSessionLabel { name, .. }
        | Op::WatchSessionLabel { name }
        | Op::ProbeWatch { name, .. }
        | Op::Probe { name, .. }
        | Op::Interrupt { name }
        | Op::Kill { name }
        | Op::Detach { name } => Some(name),
        _ => None,
    }
}

pub(super) fn allowed(op: &Op) -> bool {
    session(op).is_some()
        || matches!(
            op,
            Op::Resize { .. }
                | Op::List
                | Op::Workspaces
                | Op::Info
                | Op::Bye
                | Op::Stop
                | Op::StopDiscardDrafts
        )
}

#[derive(Default)]
pub(super) struct Routes(Vec<Peer>);

struct Peer {
    place: Place,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    stream: Option<Arc<Stream>>,
    pending: HashSet<u64>,
    channels: HashMap<u32, u32>, // keeper -> client
}

fn bye(stream: &Stream) {
    let _ = write_frame(
        &mut &*stream,
        &Frame::json(Kind::Request, &Request { id: 0, op: Op::Bye }),
    );
}

impl Drop for Peer {
    fn drop(&mut self) {
        let stream = lock(&self.state).stream.take();
        if let Some(s) = stream {
            bye(&s);
        }
    }
}

impl Routes {
    pub(super) fn request(
        &mut self,
        pool: &keepers::Host,
        conn: &Arc<Conn>,
        req: &mut Request,
    ) -> io::Result<bool> {
        self.0.retain(|p| lock(&p.state).stream.is_some());
        if let Op::Resize { channel, .. } = &mut req.op {
            for peer in &self.0 {
                if let Some((stream, id)) = peer.lookup(*channel, Some(req.id), false) {
                    *channel = id;
                    peer.send(conn, &stream, &Frame::json(Kind::Request, req))?;
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let Some(name) = session(&req.op) else {
            return Ok(false);
        };
        let (place, legacy) = match pool.endpoint(name, matches!(req.op, Op::Attach { .. })) {
            Ok(v) => v,
            Err(e) => {
                let reply = if e.kind() == io::ErrorKind::NotFound {
                    Reply::error(req.id, "missing", "terminal instance no longer exists")
                } else {
                    io_error(req.id, &e)
                };
                conn.reply(&reply)?;
                return Ok(true);
            }
        };
        for peer in &self.0 {
            if peer.place == place {
                let stream = {
                    let mut st = lock(&peer.state);
                    let Some(s) = st.stream.clone() else { continue };
                    st.pending.insert(req.id);
                    s
                };
                peer.send(conn, &stream, &Frame::json(Kind::Request, req))?;
                return Ok(true);
            }
        }
        match Peer::open(place, legacy, conn, req.id) {
            Ok((peer, stream)) => {
                peer.send(conn, &stream, &Frame::json(Kind::Request, req))?;
                self.0.push(peer);
            }
            Err(e) => conn.reply(&io_error(req.id, &e))?,
        }
        Ok(true)
    }

    pub(super) fn channel(&self, conn: &Conn, frame: &mut Frame) -> io::Result<bool> {
        if !matches!(frame.kind, Kind::Data | Kind::Credit | Kind::Close) {
            return Ok(false);
        }
        let front = frame.channel()?.0;
        let close = frame.kind == Kind::Close;
        for peer in &self.0 {
            if let Some((stream, id)) = peer.lookup(front, None, close) {
                frame.body[..4].copy_from_slice(&id.to_be_bytes());
                peer.send(conn, &stream, frame)?;
                if close && retire(&peer.state) {
                    bye(&stream);
                }
                return Ok(true);
            }
        }
        Ok(false)
    }
}

// A connected workspace must not keep an empty keeper alive. Registration
// and retirement use the same mutex so a new request cannot be lost.
fn retire(state: &Mutex<State>) -> bool {
    let mut st = lock(state);
    st.channels.is_empty() && st.pending.is_empty() && st.stream.take().is_some()
}

impl Peer {
    fn lookup(&self, front: u32, pending: Option<u64>, close: bool) -> Option<(Arc<Stream>, u32)> {
        let mut st = lock(&self.state);
        let stream = st.stream.clone()?;
        let id = st
            .channels
            .iter()
            .find_map(|(k, v)| (*v == front).then_some(*k))?;
        if let Some(rid) = pending {
            st.pending.insert(rid);
        }
        if close {
            st.channels.remove(&id);
        }
        Some((stream, id))
    }

    fn open(
        place: Place,
        legacy: bool,
        conn: &Arc<Conn>,
        rid: u64,
    ) -> io::Result<(Self, Arc<Stream>)> {
        let stream = Arc::new(place.connect()?);
        let _ = stream.set_recv_timeout(Some(Duration::from_secs(10)));
        let w = crate::client::handshake(&mut &*stream, &mut &*stream, place.read_token()?)?;
        let _ = stream.set_recv_timeout(None);
        if w.can.iter().any(|c| c == CAN_TERMINAL_MANAGER)
            || w.can.iter().any(|c| c == CAN_TERMINAL_KEEPER) == legacy
        {
            return Err(io::Error::other("unexpected terminal endpoint"));
        }
        let state = Arc::new(Mutex::new(State {
            stream: Some(stream.clone()),
            pending: HashSet::from([rid]),
            ..Default::default()
        }));
        let peer = Self {
            place,
            state: state.clone(),
        };
        let reader = stream.clone();
        let conn = conn.clone();
        std::thread::Builder::new().spawn(move || {
            if receive(&reader, &state, &conn).is_err() {
                let _ = lost(&state, &conn);
            }
        })?;
        Ok((peer, stream))
    }

    fn send(&self, conn: &Conn, stream: &Stream, frame: &Frame) -> io::Result<()> {
        if write_frame(&mut &*stream, frame).is_err() {
            lost(&self.state, conn)?;
        }
        Ok(())
    }
}

fn lost(state: &Mutex<State>, conn: &Conn) -> io::Result<()> {
    let st = std::mem::take(&mut *lock(state));
    for id in st.pending {
        conn.reply(&Reply::error(id, "io", "terminal endpoint disconnected"))?;
    }
    for channel in st.channels.into_values() {
        conn.send(&Frame::close(
            channel,
            &Closed {
                error: Some("terminal endpoint disconnected".into()),
                ..Default::default()
            },
        ))?;
    }
    Ok(())
}

fn receive(stream: &Stream, state: &Mutex<State>, conn: &Conn) -> io::Result<()> {
    // A resumed screen can include a bounded scrollback. Reassemble a
    // split reply before translating its channel, then let Conn::reply split
    // it again for clients that support parts.
    let mut parts = HashMap::<u64, Vec<u8>>::new();
    let mut buffered = 0usize;
    while let Some(mut frame) = read_frame(&mut &*stream)? {
        if frame.kind == Kind::Part {
            let (id, last, data) = frame.parse_part()?;
            if !lock(state).pending.contains(&id)
                || data.is_empty()
                || data.len() > MAX_REPLY - buffered
            {
                return Err(io::Error::other("invalid terminal reply part"));
            }
            buffered += data.len();
            parts.entry(id).or_default().extend_from_slice(data);
            if !last {
                continue;
            }
            let body = parts.remove(&id).expect("just inserted");
            buffered -= body.len();
            frame = Frame::new(Kind::Reply, body);
            if frame.parse::<Reply>()?.id != id {
                return Err(io::Error::other("mismatched terminal reply"));
            }
        }
        match frame.kind {
            Kind::Reply => {
                let mut reply = frame.parse::<Reply>()?;
                {
                    let mut st = lock(state);
                    if !st.pending.contains(&reply.id) {
                        return Err(io::Error::other("unknown terminal request"));
                    }
                    if let Some(channel) = reply.ok.as_mut().and_then(|v| v.get_mut("channel")) {
                        let id = serde_json::from_value::<u32>(channel.clone())?;
                        let front = conn.next_channel.fetch_add(1, Ordering::Relaxed);
                        st.channels.insert(id, front);
                        *channel = front.into();
                    }
                    st.pending.remove(&reply.id);
                }
                conn.reply(&reply)?;
            }
            Kind::Data | Kind::Credit | Kind::Close => {
                let id = frame.channel()?.0;
                let front = {
                    let mut st = lock(state);
                    if frame.kind == Kind::Close {
                        st.channels.remove(&id)
                    } else {
                        st.channels.get(&id).copied()
                    }
                };
                if let Some(front) = front {
                    frame.body[..4].copy_from_slice(&front.to_be_bytes());
                    conn.send(&frame)?;
                }
            }
            _ => return Err(io::Error::other("unexpected terminal frame")),
        }
        if retire(state) {
            return Ok(());
        }
    }
    Err(io::Error::other("terminal endpoint closed"))
}
