//! Sixel preview backend for terminals such as foot.
//!
//! Sixels are painted directly on the terminal grid instead of going through
//! Unicode placeholder cells. The encoder mirrors yazi's sixel driver: the
//! image is quantized with Wu's quantizer (quantette) to at most 255 colours
//! (index 0 is reserved for transparency), then emitted one pixel row at a
//! time with `$`/`-` band separators. Encoding runs on a background thread
//! because a large preview can take a few hundred milliseconds.
//!
//! tmux drops any DCS sequence larger than 1 MiB (its input buffer limit), and
//! tmux 3.8 draws Sixel itself. The encoder therefore splits an image into
//! strips under that limit at cell-row boundaries, and each strip is drawn at
//! the matching cell row. On tmux builds without native Sixel each strip is
//! sent through tmux passthrough together with its cursor movement.

use std::{
    io::{self, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
};

use image::DynamicImage;
use quantette::color_map::IndexedColorMap;
use quantette::deps::palette::Srgb;
use quantette::wu::{BinnerU8x3, WuU8x3};
use quantette::PaletteSize;
use ratatui::layout::Rect;

use super::kitty::{self, FontSize, Settings};

/// One Sixel DCS image positioned `row` cells below the preview rect.
pub struct Strip {
    pub row: u16,
    pub data: Vec<u8>,
}

/// Shared slot holding the latest encoded generation.
type Encoded = Arc<Mutex<Option<(u64, Arc<Vec<Strip>>)>>>;

/// Keep each DCS well under tmux's 1 MiB input buffer limit. The palette text
/// and tmux passthrough wrapper add only a few kilobytes.
const MAX_DCS_BYTES: usize = 850_000;

/// A sixel image for a fixed cell area and zoom level.
pub struct SixelState {
    font: FontSize,
    wrap_tmux: bool,
    settings: Settings,
    img: Arc<DynamicImage>,
    cells: Option<((u16, u16), u32)>,
    zoom: u32,
    gen: u64,
    encoded_gen: Arc<AtomicU64>,
    data: Encoded,
    rect: Option<Rect>,
    drawn: Option<(Rect, u64)>,
    force: bool,
}

impl SixelState {
    pub fn new(
        font: FontSize,
        wrap_tmux: bool,
        settings: Settings,
        img: impl Into<Arc<DynamicImage>>,
    ) -> Self {
        Self {
            font,
            wrap_tmux,
            settings,
            img: img.into(),
            cells: None,
            zoom: 100,
            gen: 0,
            encoded_gen: Arc::new(AtomicU64::new(0)),
            data: Arc::new(Mutex::new(None)),
            rect: None,
            drawn: None,
            force: false,
        }
    }

    pub fn wrap_tmux(&self) -> bool {
        self.wrap_tmux
    }

    /// Set the zoom percentage (100 = fit). A change re-encodes the image.
    pub fn set_zoom(&mut self, percent: u32) {
        let percent = percent.max(100);
        if self.zoom != percent {
            self.zoom = percent;
            self.cells = None;
            self.force = true;
        }
    }

    pub fn forget_drawn(&mut self) {
        self.drawn = None;
    }

    pub fn drawn(&self) -> Option<(Rect, u64)> {
        self.drawn
    }

    /// Ensure an encoding for `rect` exists, starting one when the area or
    /// zoom changed. Safe to call every frame.
    pub fn prepare(&mut self, rect: Rect) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        self.rect = Some(rect);
        let dims = (rect.width, rect.height);
        if self.cells != Some((dims, self.zoom)) {
            self.cells = Some((dims, self.zoom));
            self.gen += 1;
            let gen = self.gen;
            let img = Arc::clone(&self.img);
            let font = self.font;
            let zoom = self.zoom as f32 / 100.0;
            let settings = self.settings;
            let data = Arc::clone(&self.data);
            let encoded_gen = Arc::clone(&self.encoded_gen);
            let _ = thread::Builder::new()
                .name("sixel-encode".into())
                .spawn(move || {
                    let fitted = kitty::fit_to_cells_zoom(
                        &img,
                        font,
                        dims,
                        zoom,
                        settings.max,
                        settings.filter,
                    );
                    let strips = encode(&fitted, u32::from(font.1));
                    if std::env::var_os("NNNYAZ_DEBUG").is_some() {
                        let bytes: usize = strips.iter().map(|s| s.data.len()).sum();
                        eprintln!(
                            "sixel: encoded gen={gen} cells={dims:?} strips={} bytes={bytes}",
                            strips.len()
                        );
                    }
                    if let Ok(mut slot) = data.lock() {
                        // A newer generation may have finished first; never
                        // replace it with stale pixels.
                        if slot.as_ref().is_none_or(|(old, _)| gen >= *old) {
                            *slot = Some((gen, Arc::new(strips)));
                        }
                    }
                    encoded_gen.fetch_max(gen, Ordering::SeqCst);
                });
        }
        if self.force {
            self.force = false;
            self.drawn = None;
        }
    }

    /// The encoded image and generation, when the current request is done.
    pub fn ready(&self) -> Option<(Rect, u64, Arc<Vec<Strip>>)> {
        let rect = self.rect?;
        let gen = self.gen;
        if self.encoded_gen.load(Ordering::SeqCst) < gen {
            return None;
        }
        let (data_gen, data) = self.data.lock().ok()?.clone()?;
        if data_gen != gen {
            return None;
        }
        Some((rect, gen, data))
    }

    /// The most recently completed encoding generation.
    pub fn encoded_gen(&self) -> u64 {
        self.encoded_gen.load(Ordering::SeqCst)
    }

    pub fn mark_drawn(&mut self, rect: Rect, gen: u64) {
        self.drawn = Some((rect, gen));
    }
}

/// Quantized image: palette indices per pixel (`u16::MAX` = transparent) and
/// the palette. Palette index 0 is left free for transparency when the image
/// has alpha, so opaque pixels are shifted by one.
struct Indexed {
    width: usize,
    height: usize,
    indices: Vec<u16>,
    palette: Vec<Srgb<u8>>,
    offset: u8,
}

fn index_image(img: &DynamicImage) -> Option<Indexed> {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let (w, h) = (w as usize, h as usize);
    let has_alpha = rgba.pixels().any(|p| p[3] < 128);

    let mut sample: Vec<Srgb<u8>> = Vec::new();
    for p in rgba.pixels() {
        if p[3] >= 128 {
            sample.push(Srgb::new(p[0], p[1], p[2]));
        }
    }
    if sample.is_empty() {
        return Some(Indexed {
            width: w,
            height: h,
            indices: vec![u16::MAX; w * h],
            palette: Vec::new(),
            offset: 0,
        });
    }

    let colors = 256u16 - u16::from(has_alpha);
    let wu = WuU8x3::run_slice(&sample, BinnerU8x3::rgb()).ok()?;
    let color_map = wu.color_map(PaletteSize::try_from(colors).ok()?);
    let mapped = color_map.map_to_indices(&sample);
    let palette = color_map.into_palette().into_vec();

    let offset = u8::from(has_alpha);
    let mut indices = Vec::with_capacity(w * h);
    let mut next = 0usize;
    for p in rgba.pixels() {
        if p[3] < 128 {
            indices.push(u16::MAX);
        } else {
            indices.push(u16::from(mapped[next]) + u16::from(offset));
            next += 1;
        }
    }
    Some(Indexed {
        width: w,
        height: h,
        indices,
        palette,
        offset,
    })
}

fn palette_defs(palette: &[Srgb<u8>], offset: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(palette.len() * 20);
    for (i, c) in palette.iter().enumerate() {
        let _ = write!(
            out,
            "#{};2;{};{};{}",
            i + usize::from(offset),
            u16::from(c.red) * 100 / 255,
            u16::from(c.green) * 100 / 255,
            u16::from(c.blue) * 100 / 255
        );
    }
    out
}

/// Encode an RGBA image as one or more sixel strips. Transparent pixels are
/// emitted as `?` runs, which advance the sixel cursor without painting.
pub fn encode(img: &DynamicImage, cell_height: u32) -> Vec<Strip> {
    encode_with_limit(img, cell_height, MAX_DCS_BYTES)
}

fn encode_with_limit(img: &DynamicImage, cell_height: u32, max_dcs: usize) -> Vec<Strip> {
    let Some(idx) = index_image(img) else {
        return Vec::new();
    };
    let (w, h) = (idx.width, idx.height);
    if idx.palette.is_empty() {
        return vec![Strip {
            row: 0,
            data: transparent(w as u32, h as u32),
        }];
    }
    let defs = palette_defs(&idx.palette, idx.offset);

    // Encode every row once at its global band position. One DCS is enough
    // unless it would exceed the terminal's buffer limit (tmux).
    let mut rows = Vec::new();
    for y in 0..h {
        push_row(
            &mut rows,
            &idx.indices[y * w..(y + 1) * w],
            b'?' + (1 << (y % 6)),
        );
        rows.push(b'$');
        if y % 6 == 5 && y + 1 < h {
            rows.push(b'-');
        }
    }
    let header = format!("\x1bP9;1q\"1;1;{w};{h}");
    if header.len() + defs.len() + rows.len() + 2 <= max_dcs {
        let mut data = Vec::with_capacity(header.len() + defs.len() + rows.len() + 2);
        data.extend_from_slice(header.as_bytes());
        data.extend_from_slice(&defs);
        data.extend_from_slice(&rows);
        data.extend_from_slice(b"\x1b\\");
        return vec![Strip { row: 0, data }];
    }

    // Too big for a single DCS: split at cell-row boundaries, so each strip
    // can be placed by moving the cursor to the matching cell row.
    let cell_rows = cell_height.max(1) as usize;
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < h {
        let mut end = start;
        let mut band: Vec<u8> = Vec::new();
        while end < h {
            let chunk_end = (end + cell_rows).min(h);
            let mut chunk = Vec::new();
            for y in end..chunk_end {
                let local = y - start;
                push_row(
                    &mut chunk,
                    &idx.indices[y * w..(y + 1) * w],
                    b'?' + (1 << (local % 6)),
                );
                chunk.push(b'$');
                if local % 6 == 5 && y + 1 < h {
                    chunk.push(b'-');
                }
            }
            if end > start && band.len() + chunk.len() + defs.len() + 40 > max_dcs {
                break;
            }
            band.extend_from_slice(&chunk);
            end = chunk_end;
        }
        while band.last() == Some(&b'-') {
            band.pop();
        }
        let band_h = end - start;
        let mut data = Vec::with_capacity(band.len() + defs.len() + 40);
        let _ = write!(data, "\x1bP9;1q\"1;1;{w};{band_h}");
        data.extend_from_slice(&defs);
        data.extend_from_slice(&band);
        data.extend_from_slice(b"\x1b\\");
        out.push(Strip {
            row: (start / cell_rows) as u16,
            data,
        });
        start = end;
    }
    out
}

fn push_usize(out: &mut Vec<u8>, mut n: usize) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

fn push_row(out: &mut Vec<u8>, row: &[u16], c: u8) {
    let mut x = 0usize;
    while x < row.len() {
        let value = row[x];
        let mut end = x + 1;
        while end < row.len() && row[end] == value {
            end += 1;
        }
        let count = end - x;
        if value == u16::MAX {
            if count > 1 {
                out.push(b'!');
                push_usize(out, count);
            }
            out.push(b'?');
        } else {
            out.push(b'#');
            push_usize(out, usize::from(value));
            if count > 1 {
                out.push(b'!');
                push_usize(out, count);
            }
            out.push(c);
        }
        x = end;
    }
}

/// A fully transparent sixel of the requested size.
fn transparent(w: u32, h: u32) -> Vec<u8> {
    format!("\x1bP9;1q\"1;1;{w};{h}\x1b\\").into_bytes()
}

/// Wrap one complete inner sequence (cursor save, move, sixel DCS, restore)
/// in tmux passthrough. Keeping the cursor movement inside the passthrough
/// DCS makes the outer terminal draw the strip at the pane's coordinates;
/// tmux itself would consume a cursor move written outside it.
fn wrap_tmux_block(inner: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(inner.len() + 16);
    out.extend_from_slice(b"\x1bPtmux;");
    for &b in inner {
        if b == 0x1b {
            out.push(0x1b);
        }
        out.push(b);
    }
    out.extend_from_slice(b"\x1b\\");
    out
}

/// Paint ready sixel strips at `rect` (cell coordinates), saving and restoring
/// the text cursor so ratatui's cursor tracking stays valid. When `wrap_tmux`
/// is true (tmux without native Sixel), each strip and its cursor move travel
/// inside one tmux passthrough DCS.
pub fn draw(rect: Rect, strips: &[Strip], wrap_tmux: bool) -> io::Result<()> {
    let mut seq = Vec::new();
    for strip in strips {
        let mut block = Vec::with_capacity(strip.data.len() + 32);
        block.extend_from_slice(b"\x1b7");
        let _ = write!(
            block,
            "\x1b[{};{}H",
            u32::from(rect.y) + u32::from(strip.row) + 1,
            u32::from(rect.x) + 1
        );
        block.extend_from_slice(&strip.data);
        block.extend_from_slice(b"\x1b8");
        if wrap_tmux {
            seq.extend_from_slice(&wrap_tmux_block(&block));
        } else {
            seq.extend_from_slice(&block);
        }
    }
    if super::relay::write_bytes(&seq) {
        return Ok(());
    }
    let mut out = io::stdout().lock();
    out.write_all(&seq)?;
    out.flush()
}

/// Erase a previously painted sixel by writing spaces over its cells. Foot
/// (and tmux's image grid) drop images when their cells are overwritten.
pub fn clear(rect: Rect) -> io::Result<()> {
    let spaces = " ".repeat(rect.width as usize);
    let mut seq = Vec::with_capacity(64 + rect.height as usize * (spaces.len() + 12));
    seq.extend_from_slice(b"\x1b7\x1b[0m");
    for y in rect.y..rect.y + rect.height {
        seq.extend_from_slice(format!("\x1b[{};{}H{}", y + 1, rect.x + 1, spaces).as_bytes());
    }
    seq.extend_from_slice(b"\x1b8");
    if super::relay::write_bytes(&seq) {
        return Ok(());
    }
    let mut out = io::stdout().lock();
    out.write_all(&seq)?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn encodes_opaque_pixels_and_transparency() {
        let mut img = RgbaImage::new(4, 7);
        for x in 0..4 {
            img.put_pixel(x, 0, Rgba([255, 0, 0, 255]));
        }
        let out = encode(&DynamicImage::ImageRgba8(img), 1);
        let text = String::from_utf8(out[0].data.clone()).unwrap();
        assert!(text.starts_with("\x1bP9;1q\"1;1;4;7"));
        assert!(text.contains('$'));
        assert!(text.contains('?'));
        assert!(text.ends_with("\x1b\\"));
    }

    #[test]
    fn transparent_image_has_no_palette() {
        let img = RgbaImage::new(4, 7);
        let out = encode(&DynamicImage::ImageRgba8(img), 1);
        assert_eq!(out.len(), 1);
        let text = String::from_utf8(out[0].data.clone()).unwrap();
        assert_eq!(text, "\x1bP9;1q\"1;1;4;7\x1b\\");
    }

    #[test]
    fn splits_strips_at_cell_row_boundaries() {
        let mut img = RgbaImage::new(64, 30);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgba([
                (x * 37 % 256) as u8,
                (y * 53 % 256) as u8,
                ((x + y) * 29 % 256) as u8,
                255,
            ]);
        }
        // The 256-colour palette definition alone is a few kilobytes, so use
        // a limit just above one 2-pixel cell row to force splitting.
        let strips = encode_with_limit(&DynamicImage::ImageRgba8(img), 2, 5000);
        assert!(strips.len() > 1);
        assert_eq!(strips[0].row, 0);
        let mut next_row = 0;
        for (i, s) in strips.iter().enumerate() {
            assert!(s.data.len() <= 5500, "strip too big: {}", s.data.len());
            assert!(s.data.starts_with(b"\x1bP9;1q\"1;1;64;"));
            assert!(s.data.ends_with(b"\x1b\\"));
            assert_eq!(s.row as usize, next_row / 2);
            let head = String::from_utf8_lossy(&s.data[..s.data.len().min(40)]).into_owned();
            let h: usize = head
                .split("\"1;1;64;")
                .nth(1)
                .map(|v| {
                    v.chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                })
                .and_then(|v| v.parse().ok())
                .unwrap();
            if i + 1 < strips.len() {
                assert_eq!(h % 2, 0, "strip must end on a cell row boundary");
            }
            next_row += h;
        }
        assert_eq!(next_row, 30);
    }

    #[test]
    fn tmux_wrapper_doubles_escapes() {
        let inner = b"\x1b7\x1b[5;5H\x1bP9;1q\"1;1;1;1\x1b\\\x1b8";
        let out = wrap_tmux_block(inner);
        assert!(out.starts_with(b"\x1bPtmux;\x1b\x1b7"));
        assert!(out.ends_with(b"\x1b\\"));
    }
}
