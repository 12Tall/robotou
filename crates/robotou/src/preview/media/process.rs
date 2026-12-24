//! Decode in a disposable helper. Neither URLs nor file names are command-line arguments.
//! One outstanding request bounds memory even if the decoder or the UI stalls.
use super::{player::Player, source::Track};
use robotou_core::t;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    process::{Child, Command, Stdio},
    sync::{
        mpsc::{self, Receiver, SyncSender},
        Arc,
    },
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) enum Action {
    Toggle,
    Pause,
    Resume(f64),
    Seek(i32),
    Percent(u8),
    Volume(i32),
    Mute,
    Speed(i8),
    Audio,
    Subtitles,
    Play,
}
#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub(super) struct Status {
    pub paused: bool,
    pub muted: bool,
    pub ended: bool,
    pub volume: u8,
    pub speed: f64,
    pub aid: u32,
    pub sid: u32,
    pub position: f64,
    pub duration: f64,
    pub seekable: bool,
    pub audio: bool,
    pub video: bool,
}
#[derive(Serialize, Deserialize)]
struct Request {
    size: (u32, u32),
    actions: Vec<Action>,
}
#[derive(Serialize, Deserialize)]
struct Header {
    status: Status,
    frame: bool,
}
pub(super) struct Frame {
    pub size: (u32, u32),
    pub rgba: Arc<[u8]>,
}
type Reply = Result<(Status, Option<Frame>), bool>;
fn read_line(reader: &mut impl BufRead) -> io::Result<String> {
    let mut text = String::new();
    reader.take(32768).read_line(&mut text)?;
    if !text.ends_with('\n') {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(text)
}

fn perform(p: &mut Player, action: Action) {
    use Action::*;
    let _ = match action {
        Toggle => {
            if p.flag("eof-reached") {
                let _ = p.command(&["seek", "0", "absolute"]);
                p.command(&["set", "pause", "no"])
            } else {
                p.command(&["cycle", "pause"])
            }
        }
        Pause => p.command(&["set", "pause", "yes"]),
        Resume(position) => p.command(&["seek", &position.to_string(), "absolute+exact"]),
        Seek(n) => p.command(&["seek", &n.to_string(), "relative+exact"]),
        Percent(n) => {
            // Percent seeking can resolve to an earlier keyframe in segmented HLS.
            let Some(duration) = p.number("duration") else {
                return;
            };
            let time = duration * f64::from(n.min(100)) / 100.;
            p.command(&["seek", &time.to_string(), "absolute+exact"])
        }
        Volume(n) => {
            let volume = (p.number("volume").unwrap_or(70.) + n as f64).clamp(0., 100.);
            let _ = p.command(&["set", "mute", "no"]);
            p.command(&["set", "volume", &volume.to_string()])
        }
        Mute => p.command(&["cycle", "mute"]),
        Play => p.command(&["set", "pause", "no"]),
        Speed(step) => {
            let speed = if step == 0 {
                1.0
            } else {
                (p.number("speed").unwrap_or(1.) + 0.25 * f64::from(step)).clamp(0.25, 4.)
            };
            p.command(&["set", "speed", &speed.to_string()])
        }
        Audio => p.command(&["cycle", "aid"]),
        Subtitles => p.command(&["cycle", "sid"]),
    };
}

fn status(p: &Player) -> Status {
    Status {
        paused: p.flag("pause"),
        muted: p.flag("mute"),
        ended: p.flag("eof-reached"),
        speed: p.number("speed").unwrap_or(1.),
        aid: p.number("aid").unwrap_or(0.) as u32,
        sid: p.number("sid").unwrap_or(0.) as u32,
        volume: p.number("volume").unwrap_or(0.) as u8,
        position: p.number("time-pos").unwrap_or(0.).max(0.),
        duration: p.number("duration").unwrap_or(0.).max(0.),
        seekable: p.flag("seekable"),
        audio: p.number("audio-params/samplerate").is_some(),
        video: p.number("width").is_some(),
    }
}

pub(crate) fn helper() -> anyhow::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::BufWriter::new(io::stdout().lock());
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Init {
        File(String, bool),
        Blocks(String, i32, u64),
    }
    let (source, network, blocks) = match serde_json::from_str(&read_line(&mut input)?)? {
        Init::File(source, network) => (source, network, false),
        Init::Blocks(source, fd, len) => {
            super::blocks::init(fd, len)?;
            (source, false, true)
        }
    };
    let mut p = match Player::open(&source, network, blocks) {
        Ok(p) => p,
        Err(err) => {
            writeln!(
                output,
                "{}",
                if err.contains("libmpv") {
                    "missing"
                } else {
                    "failed"
                }
            )?;
            output.flush()?;
            return Ok(());
        }
    };
    let mut last = (0, 0);
    let mut resume = None;
    while let Ok(line) = read_line(&mut input) {
        let Request {
            size: (w, h),
            actions,
        } = serde_json::from_str(&line)?;
        anyhow::ensure!((1..=1920).contains(&w) && (1..=1080).contains(&h));
        for action in actions {
            if let Action::Resume(time) = action {
                resume = Some(time);
            } else {
                perform(&mut p, action);
            }
        }
        if p.flag("seekable") {
            if let Some(position) = resume.take() {
                perform(&mut p, Action::Resume(position));
            }
        }
        let update = p
            .poll()
            .map_err(|_| anyhow::anyhow!("media decode failed"))?;
        let status = status(&p);
        let frame = status.video && (update || last != (w, h));
        let header = Header { status, frame };
        writeln!(output, "{}", serde_json::to_string(&header)?)?;
        if frame {
            let bytes = p
                .render(w, h)
                .map_err(|_| anyhow::anyhow!("media frame failed"))?;
            output.write_all(&bytes)?;
            last = (w, h);
        }
        output.flush()?;
    }
    Ok(())
}

pub(super) struct Decoder {
    child: Option<Child>,
    send: SyncSender<Request>,
    recv: Receiver<Reply>,
    waiting: bool,
    actions: Vec<Action>,
    track: Option<Track>,
}
impl Drop for Decoder {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            // Reap outside the render loop, even if the decoder was waiting for a network read.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}
impl Decoder {
    pub fn start(track: Track) -> io::Result<Self> {
        let mut command = Command::new(std::env::current_exe()?);
        let init = if let Some(blocks) = &track.blocks {
            let (fd, len) = blocks.attach(&mut command)?;
            serde_json::to_string(&(&track.source, fd, len))?
        } else {
            serde_json::to_string(&(&track.source, track.network))?
        };
        let mut child = command
            .arg("__media_v1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env("LC_NUMERIC", "C")
            .spawn()?;
        let mut writer = child.stdin.take().unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let (send, requests) = mpsc::sync_channel::<Request>(1);
        let (replies, recv) = mpsc::sync_channel(1);

        let decoder = Self {
            child: Some(child),
            send,
            recv,
            waiting: false,
            actions: Vec::new(),
            track: Some(track),
        };
        std::thread::Builder::new()
            .name("media-ipc".into())
            .spawn(move || -> io::Result<()> {
                writeln!(writer, "{init}")?;
                for request in requests {
                    writeln!(writer, "{}", serde_json::to_string(&request)?)?;
                    let line = read_line(&mut reader)?;
                    let Ok(header) = serde_json::from_str::<Header>(&line) else {
                        let _ = replies.send(Err(line.trim() == "missing"));
                        break;
                    };
                    let frame = if header.frame {
                        let (w, h) = request.size;
                        let mut rgba = vec![0; w as usize * h as usize * 4];
                        reader.read_exact(&mut rgba)?;
                        Some(Frame {
                            size: (w, h),
                            rgba: rgba.into(),
                        })
                    } else {
                        None
                    };
                    if replies.send(Ok((header.status, frame))).is_err() {
                        break;
                    }
                }
                Ok(())
            })?;
        Ok(decoder)
    }
    pub fn release(mut self) -> Track {
        self.track.take().expect("active decoder owns its source")
    }
    pub fn queue(&mut self, action: Action) {
        if matches!(action, Action::Pause) {
            self.actions.clear();
        }
        if matches!(action, Action::Percent(_))
            && matches!(self.actions.last(), Some(Action::Percent(_)))
        {
            self.actions.pop();
        }
        if self.actions.len() < 24 {
            self.actions.push(action);
        }
    }
    pub fn tick(
        &mut self,
        size: (u32, u32),
        visible: bool,
    ) -> Result<Option<(Status, Option<Frame>)>, String> {
        let failed = || t!("Cannot play this media. Check the format or stream address.");
        let mut out = None;
        if self.waiting {
            match self.recv.try_recv() {
                Ok(Ok(reply)) => {
                    self.waiting = false;
                    out = Some(reply);
                }
                Ok(Err(true)) => {
                    return Err(t!("Install libmpv.so.2 (libmpv2) to play audio and video."))
                }
                Err(mpsc::TryRecvError::Empty) => return Ok(None),
                _ => return Err(failed()),
            }
        }
        if visible || !self.actions.is_empty() {
            self.send
                .try_send(Request {
                    size,
                    actions: std::mem::take(&mut self.actions),
                })
                .map_err(|_| failed())?;
            self.waiting = true;
        }
        Ok(out)
    }
}
