//! Versioned display extension. A legacy client sends bare events and only sees text.
use super::*;
use crate::preview::inline::graphics::{Display as Caps, Layer, Paint, Placement};
use std::sync::Arc;

const PART: usize = 256 * 1024;
const MAX: usize = 56 << 20;

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Input {
    Pixels { caps: Caps, event: Option<Event> },
    Plain(Option<Event>),
}
impl Input {
    pub(super) fn split(self) -> (Caps, Option<Event>) {
        match self {
            Self::Pixels { caps, event } => (caps, event),
            Self::Plain(event) => (Caps::default(), event),
        }
    }
}
#[derive(Serialize, Deserialize)]
pub(super) struct Part {
    text: String,
    placement: Placement,
    offset: usize,
    total: usize,
    chunk: String,
}
#[derive(Default)]
pub(super) struct Outgoing {
    placement: Option<Placement>,
    offset: usize,
}
impl Outgoing {
    pub(super) fn frame(&mut self, text: String, paint: Option<Paint>) -> Result<Frame> {
        let Some(p) = paint else {
            *self = Self::default();
            return Ok(Frame::Paint(text));
        };
        if self.placement != Some(p.placement) {
            self.placement = Some(p.placement);
            self.offset = 0;
        }
        let total = p.data.len();
        if total > MAX || total == 0 || self.offset > total {
            bail!("invalid image size");
        }
        let end = (self.offset + PART).min(total);
        let mut part = Part {
            text,
            placement: p.placement,
            offset: self.offset,
            total,
            chunk: p.data[self.offset..end].to_owned(),
        };
        // A large text repaint takes precedence over image transfer.
        if serde_json::to_vec(&part)?.len() + 32 > ipc::MAX_MESSAGE {
            part.chunk.clear();
        } else {
            self.offset = end;
        }
        Ok(Frame::Image(part))
    }
}
#[derive(Default)]
pub(super) struct Incoming {
    layer: Layer,
    placement: Option<Placement>,
    total: usize,
    received: usize,
    data: String,
}
impl Incoming {
    pub(super) fn text(&mut self, out: &mut dyn Write, text: &str) -> Result<()> {
        self.layer.clear_before(out, None)?;
        self.placement = None;
        self.data = String::new();
        if !text.is_empty() {
            out.write_all(text.as_bytes())?;
            out.flush()?;
        }
        Ok(())
    }
    pub(super) fn image(&mut self, out: &mut dyn Write, part: Part, caps: Caps) -> Result<bool> {
        let p = part.placement;
        if p.protocol != caps.protocol
            || part.total == 0
            || part.total > MAX
            || part.chunk.len() > PART
            || !part.chunk.bytes().all(|b| (32..127).contains(&b))
        {
            bail!("invalid image frame");
        }
        if self.placement != Some(p) {
            self.placement = Some(p);
            self.received = 0;
            self.total = part.total;
            self.data = String::new();
        }
        if part.total != self.total
            || self.received != part.offset
            || self.received + part.chunk.len() > self.total
        {
            bail!("out of order image frame");
        }
        self.layer.clear_before(out, Some(p))?;
        out.write_all(part.text.as_bytes())?;
        if self.received < self.total {
            self.data.push_str(&part.chunk);
            self.received += part.chunk.len();
            if self.received == self.total {
                self.layer.draw(
                    out,
                    &Paint {
                        placement: p,
                        data: Arc::from(std::mem::take(&mut self.data)),
                    },
                )?;
            }
        }
        out.flush()?;
        Ok(self.received < self.total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::inline::graphics::Protocol;
    #[test]
    fn terminal_image_legacy_input_and_partial_frame_replacement() {
        let old = Some(Event::Resize(91, 20));
        let input: Input = serde_json::from_value(serde_json::to_value(&old).unwrap()).unwrap();
        assert_eq!(input.split(), (Caps::default(), old));
        let caps = Caps {
            protocol: Protocol::Kitty,
            cell: (8, 16),
        };
        let mut tx = Outgoing::default();
        let mut rx = Incoming::default();
        let mut out = Vec::new();
        let mut p = Paint {
            placement: Placement {
                id: 2,
                protocol: caps.protocol,
                x: 1,
                y: 1,
                cols: 10,
                rows: 4,
                width: 80,
                height: 64,
            },
            data: Arc::from("A".repeat(PART * 2)),
        };
        let send = |tx: &mut Outgoing, p: &Paint| {
            let Frame::Image(frame) = tx.frame(String::new(), Some(p.clone())).unwrap() else {
                panic!()
            };
            assert!(serde_json::to_vec(&frame).unwrap().len() < ipc::MAX_MESSAGE);
            frame
        };
        assert!(rx.image(&mut out, send(&mut tx, &p), caps).unwrap());
        assert!(out.is_empty());
        p.placement.id += 1;
        p.data = Arc::from("AAAA");
        assert!(!rx.image(&mut out, send(&mut tx, &p), caps).unwrap());
        assert!(out.len() < 256);
        let previous = out.len();
        rx.image(&mut out, send(&mut tx, &p), caps).unwrap();
        assert_eq!(previous, out.len());
        rx.text(&mut out, "done").unwrap();
        assert!(String::from_utf8(out).unwrap().contains("a=d,d=I"));
        assert!(rx.image(&mut Vec::new(), send(&mut tx, &p), caps).is_err());
    }
}
