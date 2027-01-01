//! Sixel preview backend for terminals such as foot.
//!
//! Sixels are painted directly on the terminal grid instead of going through
//! Unicode placeholder cells. The encoder mirrors yazi's sixel driver: the
//! image is quantized to at most 255 colours (index 0 is reserved for
//! transparency), then emitted one pixel row at a time with `$`/`-` band
//! separators. Encoding runs on a background thread because a large preview
//! can take a few hundred milliseconds.
//!
//! tmux drops any DCS sequence larger than 1 MiB (its input buffer limit), and
//! tmux 3.8 draws Sixel itself. The encoder therefore splits an image into
//! strips under that limit at cell-row boundaries, and each strip is drawn at
//! the matching cell row. On tmux builds without native Sixel each strip is
//! sent through tmux passthrough together with its cursor movement.

use std::{
    fmt::Write as _,
    io::{self, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
};

use image::DynamicImage;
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

/// 32×32×32 nearest-palette lookup (5 bits per channel).
fn palette_lut(palette: &[u8], colors: usize) -> Vec<u8> {
    let mut lut = vec![0u8; 32 * 32 * 32];
    for r in 0..32usize {
        let rv = (r * 8 + 4) as i32;
        for g in 0..32usize {
            let gv = (g * 8 + 4) as i32;
            for b in 0..32usize {
                let bv = (b * 8 + 4) as i32;
                let mut best = 0usize;
                let mut bestd = i32::MAX;
                for i in 0..colors {
                    let dr = rv - i32::from(palette[i * 3]);
                    let dg = gv - i32::from(palette[i * 3 + 1]);
                    let db = bv - i32::from(palette[i * 3 + 2]);
                    let d = dr * dr + dg * dg + db * db;
                    if d < bestd {
                        bestd = d;
                        best = i;
                    }
                }
                lut[(r << 10) | (g << 5) | b] = best as u8;
            }
        }
    }
    lut
}

/// Encode an RGBA image as one or more sixel strips. Transparent pixels are
/// emitted as `?` runs, which advance the sixel cursor without painting.
pub fn encode(img: &DynamicImage, cell_height: u32) -> Vec<Strip> {
    encode_with_limit(img, cell_height, MAX_DCS_BYTES)
}

fn encode_with_limit(img: &DynamicImage, cell_height: u32, max_dcs: usize) -> Vec<Strip> {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return Vec::new();
    }

    let has_alpha = rgba.pixels().any(|p| p[3] == 0);
    let mut sample = Vec::with_capacity(rgba.len());
    for p in rgba.pixels() {
        if p[3] != 0 {
            sample.extend_from_slice(&[p[0], p[1], p[2], 255]);
        }
    }

    if sample.is_empty() {
        return vec![Strip {
            row: 0,
            data: transparent(w, h),
        }];
    }

    let colors = if has_alpha { 255 } else { 256 };
    let samplefac = if sample.len() / 4 > 250_000 { 20 } else { 10 };
    let quant = color_quant::NeuQuant::new(samplefac, colors, &sample);
    let palette = quant.color_map_rgb();
    let offset = u8::from(has_alpha);
    // Nearest-palette lookup for every 5-bit-per-channel colour. Building the
    // 32³ table costs a few milliseconds once; mapping each pixel through
    // `NeuQuant::index_of` (a search over the palette) for a full preview can
    // take tens of milliseconds, so the table pays for itself immediately.
    let lut = palette_lut(&palette, colors);

    let wu = w as usize;
    let hu = h as usize;
    // 0xffff marks a transparent pixel; other values are palette indexes
    // already shifted by the transparency offset.
    let mut indices = Vec::with_capacity(wu * hu);
    for p in rgba.pixels() {
        indices.push(if p[3] == 0 {
            u16::MAX
        } else {
            let key = (usize::from(p[0]) >> 3) << 10
                | (usize::from(p[1]) >> 3) << 5
                | usize::from(p[2]) >> 3;
            u16::from(lut[key]) + u16::from(offset)
        });
    }

    let mut palette_defs = String::new();
    for i in 0..colors {
        let (r, g, b) = (palette[i * 3], palette[i * 3 + 1], palette[i * 3 + 2]);
        let _ = write!(
            palette_defs,
            "#{};2;{};{};{}",
            i + offset as usize,
            u16::from(r) * 100 / 255,
            u16::from(g) * 100 / 255,
            u16::from(b) * 100 / 255
        );
    }

    // Split at cell-row boundaries, so each strip can be placed by moving the
    // cursor to the matching cell row. This keeps the strips aligned in tmux
    // (which sizes and crops each image to its own cell grid).
    let cell_rows = (cell_height.max(1)) as usize;
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < hu {
        let mut end = start;
        let mut size = palette_defs.len() + 64;
        while end < hu {
            let cell_end = (end + cell_rows).min(hu);
            let mut cell_size = 0usize;
            for y in end..cell_end {
                cell_size += row_size(&indices[y * wu..(y + 1) * wu]);
            }
            if end > start && size + cell_size > max_dcs {
                break;
            }
            size += cell_size;
            end = cell_end;
        }
        let band_h = end - start;
        let mut band = String::with_capacity(size + 32);
        let _ = write!(band, "\x1bP9;1q\"1;1;{w};{band_h}");
        band.push_str(&palette_defs);
        for y in start..end {
            let local = y - start;
            let row = &indices[y * wu..(y + 1) * wu];
            push_row(&mut band, row, (b'?' + (1 << (local % 6))) as char);
            band.push('$');
            if local % 6 == 5 && y + 1 < end {
                band.push('-');
            }
        }
        band.push_str("\x1b\\");
        out.push(Strip {
            row: (start / cell_rows) as u16,
            data: band.into_bytes(),
        });
        start = end;
    }
    out
}

fn digits(mut n: usize) -> usize {
    let mut d = 1;
    while n >= 10 {
        n /= 10;
        d += 1;
    }
    d
}

/// Exact encoded size of one row, including its trailing `$` and possible
/// `-` separator.
fn row_size(row: &[u16]) -> usize {
    let mut len = 2; // '$' plus room for a possible '-'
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
                len += 1 + digits(count); // !N
            }
            len += 1; // ?
        } else {
            len += 1 + digits(usize::from(value)); // #N
            if count > 1 {
                len += 1 + digits(count); // !N
            }
            len += 1; // sixel data character
        }
        x = end;
    }
    len
}

fn push_row(out: &mut String, row: &[u16], c: char) {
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
                let _ = write!(out, "!{count}");
            }
            out.push('?');
        } else {
            let _ = write!(out, "#{value}");
            if count > 1 {
                let _ = write!(out, "!{count}");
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
        seq.extend_from_slice(
            format!("\x1b[{};{}H{}", y + 1, rect.x + 1, spaces).as_bytes(),
        );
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
    fn splits_strips_at_cell_row_boundaries() {
        let mut img = RgbaImage::new(64, 30);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgba([(x * 37 % 256) as u8, (y * 53 % 256) as u8, ((x + y) * 29 % 256) as u8, 255]);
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
                .map(|v| v.chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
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
    fn lut_maps_colours_to_nearest_palette_entry() {
        let palette = vec![0, 0, 0, 255, 255, 255, 255, 0, 0];
        let lut = palette_lut(&palette, 3);
        let idx = |r: u8, g: u8, b: u8| {
            lut[(usize::from(r) >> 3) << 10 | (usize::from(g) >> 5) << 5 | usize::from(b) >> 3]
        };
        assert_eq!(idx(250, 2, 2), 2);
        assert_eq!(idx(2, 2, 2), 0);
        assert_eq!(idx(250, 250, 250), 1);
    }

    #[test]
    fn tmux_wrapper_doubles_escapes() {
        let inner = b"\x1b7\x1b[5;5H\x1bP9;1q\"1;1;1;1\x1b\\\x1b8";
        let out = wrap_tmux_block(inner);
        assert!(out.starts_with(b"\x1bPtmux;\x1b\x1b7"));
        assert!(out.ends_with(b"\x1b\\"));
    }
}
