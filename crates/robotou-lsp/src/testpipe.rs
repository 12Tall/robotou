//! In-memory pipes for tests: a reader and writer pair connected to each other.

use std::io::{self, Read, Write};
use std::sync::mpsc::{channel, Receiver, Sender};

/// A boxed reader and writer, one end of a pipe.
pub type Half = (Box<dyn Read + Send>, Box<dyn Write + Send>);

/// Reader side of an in-memory pipe.
pub struct ChannelReader {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Writer side of an in-memory pipe.
pub struct ChannelWriter(pub Sender<Vec<u8>>);

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .send(buf.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "peer gone"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A reader and writer pair connected to each other, as `(reader, writer)` for each side.
pub fn pipe_pair() -> (Half, Half) {
    let (a_tx, a_rx) = channel();
    let (b_tx, b_rx) = channel();
    let a = (
        Box::new(ChannelReader {
            rx: b_rx,
            buf: Vec::new(),
            pos: 0,
        }) as Box<dyn Read + Send>,
        Box::new(ChannelWriter(a_tx)) as Box<dyn Write + Send>,
    );
    let b = (
        Box::new(ChannelReader {
            rx: a_rx,
            buf: Vec::new(),
            pos: 0,
        }) as Box<dyn Read + Send>,
        Box::new(ChannelWriter(b_tx)) as Box<dyn Write + Send>,
    );
    (a, b)
}
