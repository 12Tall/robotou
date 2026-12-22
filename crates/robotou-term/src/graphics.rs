use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::sync::Arc;

use base64::Engine as _;
use image::ImageReader;
use ratatui::layout::Rect;

use crate::session::Parser;

const APC_LIMIT: usize = 2 * 1024 * 1024;
const IMAGE_LIMIT: usize = 16 * 1024 * 1024;
const TOTAL_LIMIT: usize = 64 * 1024 * 1024;
const IMAGE_COUNT_LIMIT: usize = 64;
const PLACEMENT_LIMIT: usize = 256;
const MALFORMED_LIMIT: u8 = 32;

pub(crate) enum StreamPart {
    Bytes(Vec<u8>),
    Command(Vec<u8>),
}

#[derive(Default)]
enum ScanState {
    #[default]
    Ground,
    Escape,
    Apc {
        graphics: bool,
        bytes: Vec<u8>,
        escape: bool,
    },
}

#[derive(Clone)]
struct ImageData {
    width: u32,
    height: u32,
    rgba: Arc<[u8]>,
}

#[derive(Clone)]
struct Placement {
    image: u32,
    id: u32,
    line: usize,
    column: u16,
    columns: Option<u16>,
    rows: Option<u16>,
}

struct Transfer {
    params: HashMap<char, String>,
    bytes: Vec<u8>,
}

pub(crate) struct GraphicsSnapshot {
    images: HashMap<u32, ImageData>,
    placements: Vec<Placement>,
}

#[derive(Default)]
pub(crate) struct GraphicsState {
    scan: ScanState,
    tail: Vec<u8>,
    images: HashMap<u32, ImageData>,
    placements: Vec<Placement>,
    transfer: Option<Transfer>,
    total: usize,
    next_image: u32,
    malformed: u8,
    disabled: bool,
}

impl GraphicsState {
    pub(crate) fn needs_scan(&self, input: &[u8]) -> bool {
        !matches!(self.scan, ScanState::Ground)
            || input.last() == Some(&0x1b)
            || input.windows(2).any(|w| w == b"\x1b_")
    }
    pub(crate) fn scan(&mut self, input: &[u8]) -> Vec<StreamPart> {
        let mut parts = Vec::new();
        let mut ordinary = Vec::new();
        for &byte in input {
            let state = std::mem::take(&mut self.scan);
            self.scan = match state {
                ScanState::Ground if byte == 0x1b => ScanState::Escape,
                ScanState::Ground => {
                    ordinary.push(byte);
                    ScanState::Ground
                }
                ScanState::Escape if byte == b'_' => ScanState::Apc {
                    graphics: false,
                    bytes: Vec::new(),
                    escape: false,
                },
                ScanState::Escape => {
                    ordinary.extend_from_slice(&[0x1b, byte]);
                    ScanState::Ground
                }
                ScanState::Apc {
                    mut graphics,
                    mut bytes,
                    escape,
                } => {
                    if bytes.is_empty() && !graphics {
                        if byte == b'G' {
                            graphics = true;
                            ScanState::Apc {
                                graphics,
                                bytes,
                                escape: false,
                            }
                        } else {
                            // APC is an out-of-band channel. Do not pass arbitrary payloads to
                            // the terminal parser or mistake their contents for screen output.
                            bytes.push(byte);
                            ScanState::Apc {
                                graphics: false,
                                bytes,
                                escape: false,
                            }
                        }
                    } else if escape && byte == b'\\' {
                        if graphics && !self.disabled {
                            if !ordinary.is_empty() {
                                parts.push(StreamPart::Bytes(std::mem::take(&mut ordinary)));
                            }
                            parts.push(StreamPart::Command(bytes));
                        }
                        ScanState::Ground
                    } else if bytes.len() >= APC_LIMIT {
                        self.malformed();
                        ScanState::Apc {
                            graphics: false,
                            bytes: vec![0],
                            escape: byte == 0x1b,
                        }
                    } else {
                        if escape {
                            bytes.push(0x1b);
                        }
                        if byte != 0x1b {
                            bytes.push(byte);
                        }
                        ScanState::Apc {
                            graphics,
                            bytes,
                            escape: byte == 0x1b,
                        }
                    }
                }
            };
        }
        if !ordinary.is_empty() {
            parts.push(StreamPart::Bytes(ordinary));
        }
        parts
    }

    pub(crate) fn command(&mut self, parser: &Parser, command: &[u8]) -> Vec<u8> {
        if self.disabled {
            return Vec::new();
        }
        let (control, payload) = command
            .iter()
            .position(|byte| *byte == b';')
            .map_or((command, &[][..]), |at| {
                (&command[..at], &command[at + 1..])
            });
        let Some(params) = parse_params(control) else {
            self.malformed();
            return Vec::new();
        };
        let action = param_char(&params, 'a').unwrap_or('t');
        let initial = self
            .transfer
            .as_ref()
            .filter(|_| matches!(action, 't' | 'T'))
            .map_or(&params, |transfer| &transfer.params);
        let quiet = param_u32(&params, 'q')
            .or_else(|| param_u32(initial, 'q'))
            .unwrap_or(0);
        let image_id = param_u32(initial, 'i').unwrap_or(0);
        let response = |ok: bool, message: &str| {
            if image_id == 0 || quiet == 2 || (quiet == 1 && ok) {
                Vec::new()
            } else {
                let status = if ok { "OK" } else { message };
                format!("\x1b_Gi={image_id};{status}\x1b\\").into_bytes()
            }
        };
        match action {
            'q' if params.get(&'t').is_some_and(|t| t != "d") => response(false, "ENOTSUP"),
            'q' => response(
                matches!(param_u32(&params, 'f').unwrap_or(32), 24 | 32 | 100),
                "ENOTSUP",
            ),
            'd' => {
                self.delete(&params);
                response(true, "OK")
            }
            'p' => {
                if self.place(parser, &params, image_id) {
                    response(true, "OK")
                } else {
                    response(false, "ENOENT")
                }
            }
            't' | 'T' => {
                let more = param_u32(&params, 'm') == Some(1);
                let decoded = match base64::engine::general_purpose::STANDARD.decode(payload) {
                    Ok(bytes) if bytes.len() <= IMAGE_LIMIT => bytes,
                    _ => {
                        self.transfer = None;
                        self.malformed();
                        return response(false, "EINVAL");
                    }
                };
                if let Some(transfer) = &mut self.transfer {
                    if transfer.bytes.len().saturating_add(decoded.len()) > IMAGE_LIMIT {
                        self.transfer = None;
                        self.malformed();
                        return response(false, "E2BIG");
                    }
                    transfer.bytes.extend(decoded);
                    for (key, value) in params {
                        if !matches!(key, 'm' | 'q') {
                            transfer.params.insert(key, value);
                        }
                    }
                } else {
                    self.transfer = Some(Transfer {
                        params,
                        bytes: decoded,
                    });
                }
                if more {
                    return Vec::new();
                }
                let transfer = self.transfer.take().expect("transfer just created");
                match self.finish_transfer(parser, transfer) {
                    Some(_) => response(true, "OK"),
                    None => response(false, "EINVAL"),
                }
            }
            _ => response(false, "EINVAL"),
        }
    }

    fn finish_transfer(&mut self, parser: &Parser, transfer: Transfer) -> Option<u32> {
        if transfer.params.get(&'t').is_some_and(|t| t != "d") {
            return None;
        }
        let mut decoded = Vec::new();
        let bytes = match transfer.params.get(&'o').map(String::as_str) {
            None => &transfer.bytes,
            Some("z") => {
                flate2::read::ZlibDecoder::new(&transfer.bytes[..])
                    .take(IMAGE_LIMIT as u64 + 1)
                    .read_to_end(&mut decoded)
                    .ok()?;
                if decoded.len() > IMAGE_LIMIT {
                    return None;
                }
                &decoded
            }
            _ => return None,
        };
        let format = param_u32(&transfer.params, 'f').unwrap_or(32);
        let (width, height, rgba) = match format {
            24 | 32 => decode_raw(&transfer.params, bytes, format)?,
            100 => decode_png(bytes)?,
            _ => return None,
        };
        if rgba.len() > IMAGE_LIMIT {
            return None;
        }
        let requested = param_u32(&transfer.params, 'i').unwrap_or(0);
        let id = if requested == 0 {
            loop {
                self.next_image = self.next_image.wrapping_add(1).max(1);
                if !self.images.contains_key(&self.next_image) {
                    break;
                }
            }
            self.next_image
        } else {
            requested
        };
        let old = self.images.get(&id).map_or(0, |image| image.rgba.len());
        if self.images.len() >= IMAGE_COUNT_LIMIT && !self.images.contains_key(&id) {
            return None;
        }
        if self.total.saturating_sub(old).saturating_add(rgba.len()) > TOTAL_LIMIT {
            return None;
        }
        self.total = self.total.saturating_sub(old).saturating_add(rgba.len());
        self.images.insert(
            id,
            ImageData {
                width,
                height,
                rgba: rgba.into(),
            },
        );
        if param_char(&transfer.params, 'a') == Some('T') {
            self.place(parser, &transfer.params, id);
        }
        Some(id)
    }

    fn place(&mut self, parser: &Parser, params: &HashMap<char, String>, image: u32) -> bool {
        if !self.images.contains_key(&image) {
            return false;
        }
        let (row, column) = parser.screen().cursor_position();
        let id = param_u32(params, 'p').unwrap_or(0);
        self.placements
            .retain(|p| !(id != 0 && p.id == id && p.image == image));
        if self.placements.len() >= PLACEMENT_LIMIT {
            self.placements.remove(0);
        }
        self.placements.push(Placement {
            image,
            id,
            line: parser.screen().scrollback_len() + usize::from(row),
            column,
            columns: param_u32(params, 'c').and_then(|n| u16::try_from(n).ok()),
            rows: param_u32(params, 'r').and_then(|n| u16::try_from(n).ok()),
        });
        true
    }

    fn delete(&mut self, params: &HashMap<char, String>) {
        match param_char(params, 'd').unwrap_or('a') {
            'i' | 'I' => {
                let id = param_u32(params, 'i').unwrap_or(0);
                let placement = param_u32(params, 'p');
                self.placements
                    .retain(|p| p.image != id || placement.is_some_and(|pid| pid != p.id));
                if param_char(params, 'd') == Some('I')
                    && !self.placements.iter().any(|p| p.image == id)
                {
                    if let Some(image) = self.images.remove(&id) {
                        self.total = self.total.saturating_sub(image.rgba.len());
                    }
                }
            }
            'a' | 'A' => {
                self.placements.clear();
                if param_char(params, 'd').is_some_and(char::is_uppercase) {
                    self.images.clear();
                    self.total = 0;
                }
            }
            _ => {}
        }
    }

    pub(crate) fn observe(&mut self, bytes: &[u8]) {
        if self.images.is_empty() && self.transfer.is_none() {
            return;
        }
        let mut combined = std::mem::take(&mut self.tail);
        let bytes = if combined.is_empty() {
            bytes
        } else {
            combined.extend_from_slice(bytes);
            &combined
        };
        let end = &bytes[bytes.len().saturating_sub(7)..];
        if let Some(at) = end.iter().rposition(|&b| b == 0x1b) {
            self.tail.extend_from_slice(&end[at..]);
        }

        if bytes.windows(2).any(|w| w == b"\x1bc") {
            self.images.clear();
            self.placements.clear();
            self.transfer = None;
            self.total = 0;
        } else if bytes
            .windows(8)
            .any(|w| w == b"\x1b[?1049h" || w == b"\x1b[?1049l")
            || bytes.windows(4).any(|w| w == b"\x1b[2J" || w == b"\x1b[3J")
        {
            self.placements.clear();
        }
    }

    pub(crate) fn snapshot(&self) -> GraphicsSnapshot {
        GraphicsSnapshot {
            images: self.images.clone(),
            placements: self.placements.clone(),
        }
    }

    fn malformed(&mut self) {
        self.malformed = self.malformed.saturating_add(1);
        if self.malformed >= MALFORMED_LIMIT {
            self.disabled = true;
            self.transfer = None;
        }
    }
}

impl GraphicsSnapshot {
    pub(crate) fn draw(&self, area: Rect, screen: &vt100::Screen) {
        let top = screen.scrollback_len().saturating_sub(screen.scrollback());
        let bottom = top + usize::from(area.height);
        let Some(cell) = robotou_core::graphics::cell_size() else {
            return;
        };
        for placement in &self.placements {
            let Some(image) = self.images.get(&placement.image) else {
                continue;
            };
            let columns = placement
                .columns
                .unwrap_or_else(|| {
                    u16::try_from(image.width.div_ceil(u32::from(cell.0.max(1))))
                        .unwrap_or(u16::MAX)
                })
                .max(1);
            let rows = placement
                .rows
                .unwrap_or_else(|| {
                    u16::try_from(image.height.div_ceil(u32::from(cell.1.max(1))))
                        .unwrap_or(u16::MAX)
                })
                .max(1);
            let end = placement.line.saturating_add(usize::from(rows));
            if placement.line < top || end > bottom || placement.column >= area.width {
                continue;
            }
            let width = columns.min(area.width - placement.column);
            let y = area.y + u16::try_from(placement.line - top).unwrap_or(u16::MAX);
            let height = rows.min(area.bottom().saturating_sub(y));
            if width == 0 || height == 0 {
                continue;
            }
            robotou_core::graphics::image(
                Rect::new(area.x + placement.column, y, width, height),
                image.width,
                image.height,
                Arc::clone(&image.rgba),
            );
        }
    }
}

fn parse_params(control: &[u8]) -> Option<HashMap<char, String>> {
    let text = std::str::from_utf8(control).ok()?;
    let mut out = HashMap::new();
    if text.is_empty() {
        return Some(out);
    }
    for item in text.split(',') {
        let (key, value) = item.split_once('=')?;
        let mut chars = key.chars();
        let key = chars.next()?;
        if chars.next().is_some() || !key.is_ascii_alphabetic() || value.len() > 32 {
            return None;
        }
        out.insert(key, value.to_string());
    }
    Some(out)
}

fn param_u32(params: &HashMap<char, String>, key: char) -> Option<u32> {
    params.get(&key)?.parse().ok()
}

fn param_char(params: &HashMap<char, String>, key: char) -> Option<char> {
    let mut chars = params.get(&key)?.chars();
    let value = chars.next()?;
    chars.next().is_none().then_some(value)
}

fn decode_raw(
    params: &HashMap<char, String>,
    bytes: &[u8],
    format: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let width = param_u32(params, 's')?;
    let height = param_u32(params, 'v')?;
    let channels = if format == 24 { 3usize } else { 4 };
    let pixels = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    if pixels == 0
        || pixels.checked_mul(4)? > IMAGE_LIMIT
        || bytes.len() != pixels.checked_mul(channels)?
    {
        return None;
    }
    if channels == 4 {
        return Some((width, height, bytes.to_vec()));
    }
    let mut rgba = Vec::with_capacity(pixels * 4);
    for rgb in bytes.as_chunks::<3>().0 {
        rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    Some((width, height, rgba))
}

fn decode_png(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.len() > IMAGE_LIMIT {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(bytes));
    reader.set_format(image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(IMAGE_LIMIT as u64);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let (width, height) = (image.width(), image.height());
    let size = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(4)?;
    if size > IMAGE_LIMIT {
        return None;
    }
    Some((width, height, image.to_rgba8().into_raw()))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use robotou_core::graphics::Graphic;

    use super::*;

    fn parts(parts: Vec<StreamPart>) -> Vec<(&'static str, Vec<u8>)> {
        parts
            .into_iter()
            .map(|part| match part {
                StreamPart::Bytes(bytes) => ("bytes", bytes),
                StreamPart::Command(bytes) => ("command", bytes),
            })
            .collect()
    }

    #[test]
    fn non_graphics_apc_is_isolated_from_terminal_bytes() {
        let mut state = GraphicsState::default();
        assert_eq!(
            parts(state.scan(b"before\x1b_not terminal output\x1b\\after")),
            vec![("bytes", b"beforeafter".to_vec())]
        );
    }

    #[test]
    fn graphics_apc_and_terminator_may_be_split_across_reads() {
        let mut state = GraphicsState::default();
        assert_eq!(parts(state.scan(b"a\x1b")), vec![("bytes", b"a".to_vec())]);
        assert!(state.scan(b"_Gi=7;YW").is_empty());
        assert!(state.scan(b"Jj\x1b").is_empty());
        assert_eq!(
            parts(state.scan(b"\\z")),
            vec![("command", b"i=7;YWJj".to_vec()), ("bytes", b"z".to_vec()),]
        );
    }

    #[test]
    fn oversized_apc_is_dropped_and_scanning_recovers_after_terminator() {
        let mut state = GraphicsState::default();
        let mut input = b"\x1b_G".to_vec();
        input.extend(std::iter::repeat_n(b'x', APC_LIMIT + 1));
        input.extend_from_slice(b"\x1b\\visible");

        assert_eq!(
            parts(state.scan(&input)),
            vec![("bytes", b"visible".to_vec())]
        );
        assert_eq!(state.malformed, 1);
    }

    #[test]
    fn malformed_limit_disables_commands_and_terminal_reset_clears_images() {
        let mut state = GraphicsState::default();
        state.images.insert(
            3,
            ImageData {
                width: 1,
                height: 1,
                rgba: Arc::from([1, 2, 3, 4]),
            },
        );
        state.placements.push(Placement {
            image: 3,
            id: 9,
            line: 0,
            column: 0,
            columns: None,
            rows: None,
        });
        state.total = 4;
        state.transfer = Some(Transfer {
            params: HashMap::new(),
            bytes: vec![1],
        });
        for _ in 0..MALFORMED_LIMIT {
            state.malformed();
        }
        assert!(state.disabled);
        assert!(state.transfer.is_none());

        state.observe(b"prefix\x1bcsuffix");
        assert!(state.images.is_empty());
        assert!(state.placements.is_empty());
        assert_eq!(state.total, 0);
    }

    #[test]
    fn chunked_direct_transfer_and_placement_lifecycle() {
        let parser = crate::session::new_parser((8, 20));
        let mut g = GraphicsState::default();
        assert!(g
            .command(&parser, b"a=T,i=9,s=2,v=1,f=24,m=1;/wAA")
            .is_empty());
        assert_eq!(g.command(&parser, b"m=0;AP8A"), b"\x1b_Gi=9;OK\x1b\\");
        assert_eq!(g.placements.len(), 1);
        g.command(&parser, b"a=d,i=9,d=i");
        assert!(g.placements.is_empty() && g.total == 8);
        g.command(&parser, b"a=p,i=9");
        g.observe(b"\x1b[2");
        g.observe(b"J");
        assert!(g.placements.is_empty());
        g.command(&parser, b"a=d,i=9,d=I");
        assert_eq!(g.total, 0);
        assert_eq!(
            g.command(&parser, b"a=q,i=2,t=f;"),
            b"\x1b_Gi=2;ENOTSUP\x1b\\"
        );
        assert!(g.command(&parser, b"a=T,s=1,v=1,f=24;AAAA").is_empty());
    }
    #[test]
    fn snapshot_draw_records_visible_image() {
        struct RestoreCellSize(Option<(u16, u16)>);
        impl Drop for RestoreCellSize {
            fn drop(&mut self) {
                robotou_core::graphics::set_cell_size(self.0);
            }
        }

        let previous = robotou_core::graphics::cell_size();
        let _restore = RestoreCellSize(previous);
        robotou_core::graphics::set_cell_size(Some((8, 16)));
        let rgba: Arc<[u8]> = Arc::from([10, 20, 30, 255]);
        let snapshot = GraphicsSnapshot {
            images: HashMap::from([(
                1,
                ImageData {
                    width: 1,
                    height: 1,
                    rgba: Arc::clone(&rgba),
                },
            )]),
            placements: vec![Placement {
                image: 1,
                id: 0,
                line: 0,
                column: 1,
                columns: Some(2),
                rows: Some(1),
            }],
        };
        let parser =
            vt100::Parser::new(NonZeroU16::new(3).unwrap(), NonZeroU16::new(8).unwrap(), 0);

        let (_, scene) = robotou_core::graphics::capture(|| {
            snapshot.draw(Rect::new(4, 5, 8, 3), parser.screen());
        });
        assert_eq!(scene.len(), 1);
        match &scene[0] {
            Graphic::Image {
                area,
                width,
                height,
                rgba: recorded,
            } => {
                assert_eq!(*area, Rect::new(5, 5, 2, 1));
                assert_eq!((*width, *height), (1, 1));
                assert!(Arc::ptr_eq(recorded, &rgba));
            }
            other => panic!("expected image, got {other:?}"),
        }
    }
}
