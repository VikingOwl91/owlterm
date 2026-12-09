//! CPU renderer: cell grid into an XRGB pixel buffer, glyphs via swash.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use swash::scale::image::{Content, Image};
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::{CacheKey, FontRef};

use crate::proto::{FLAG_UNDERLINE, Layout, PaneId, Screen};

pub const PAD: u32 = 4;
const WINDOW_BG: u32 = 0x101010;
const ACCENT: u32 = 0x5f87d7;
const INACTIVE_BORDER: u32 = 0x303030;

/// A font face with its file contents. swash parses lazily, so loading is
/// a file read; the cache key is kept so swash's caches recognise the face.
struct Face {
    data: Vec<u8>,
    offset: u32,
    key: CacheKey,
}

impl Face {
    fn load(path: &std::path::Path, index: usize) -> Result<Self> {
        let data =
            std::fs::read(path).with_context(|| format!("reading font {}", path.display()))?;
        let font = FontRef::from_index(&data, index)
            .with_context(|| format!("{} is not a font (face {index})", path.display()))?;
        let (offset, key) = (font.offset, font.key);
        Ok(Self { data, offset, key })
    }

    fn font(&self) -> FontRef<'_> {
        FontRef {
            data: &self.data,
            offset: self.offset,
            key: self.key,
        }
    }
}

/// Where a face lives on disk: file and face index within a collection.
#[derive(Clone, PartialEq, Eq)]
struct FontFile {
    path: PathBuf,
    index: usize,
}

/// A font fontconfig suggests for characters the primary font lacks. Its
/// file is only read once a character in its coverage shows up.
struct Fallback {
    file: FontFile,
    /// Inclusive code point ranges, sorted, from fontconfig's charset.
    coverage: Vec<(u32, u32)>,
    face: Option<Result<Face, ()>>,
}

impl Fallback {
    fn covers(&self, ch: char) -> bool {
        let c = ch as u32;
        let i = self.coverage.partition_point(|&(_, hi)| hi < c);
        self.coverage.get(i).is_some_and(|&(lo, _)| lo <= c)
    }

    fn face(&mut self) -> Option<&Face> {
        let file = &self.file;
        self.face
            .get_or_insert_with(|| {
                Face::load(&file.path, file.index).map_err(|e| eprintln!("owlterm: {e:#}"))
            })
            .as_ref()
            .ok()
    }
}

pub struct Glyphs {
    face: Face,
    fallbacks: Vec<Fallback>,
    scaler: ScaleContext,
    size: f32,
    pub cell_w: u32,
    pub cell_h: u32,
    ascent: i32,
    cache: HashMap<char, Option<Image>>,
}

impl Glyphs {
    pub fn load(size: f32) -> Result<Self> {
        let mut fallbacks = fontconfig_fallbacks();
        let file = primary_font(&fallbacks)?;
        fallbacks.retain(|f| f.file != file);
        let face = Face::load(&file.path, file.index)?;
        let font = face.font();
        let m = font.metrics(&[]).scale(size);
        let advance = font
            .glyph_metrics(&[])
            .scale(size)
            .advance_width(font.charmap().map('M'));
        // swash reports descent as a positive distance below the baseline.
        let cell_w = advance.ceil() as u32;
        let cell_h = (m.ascent + m.descent + m.leading).ceil() as u32;
        if cell_w == 0 || cell_h == 0 {
            bail!("font size {size} gives an empty cell");
        }
        Ok(Self {
            ascent: m.ascent.round() as i32,
            face,
            fallbacks,
            scaler: ScaleContext::new(),
            size,
            cell_w,
            cell_h,
            cache: HashMap::new(),
        })
    }

    fn glyph(&mut self, ch: char) -> Option<&Image> {
        if !self.cache.contains_key(&ch) {
            let image = self.render(ch);
            self.cache.insert(ch, image);
        }
        self.cache.get(&ch).and_then(Option::as_ref)
    }

    /// Renders `ch` from the primary font, else from the first fallback
    /// that has it, else the primary font's missing-glyph box.
    fn render(&mut self, ch: char) -> Option<Image> {
        let mut face = &self.face;
        let mut id = face.font().charmap().map(ch);
        if id == 0 {
            for fallback in &mut self.fallbacks {
                if !fallback.covers(ch) {
                    continue;
                }
                if let Some(f) = fallback.face()
                    && let found = f.font().charmap().map(ch)
                    && found != 0
                {
                    (face, id) = (f, found);
                    break;
                }
            }
        }
        let font = face.font();
        let mut scaler = self.scaler.builder(font).size(self.size).build();
        Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
        ])
        .render(&mut scaler, id)
    }
}

/// `OWLTERM_FONT`, else fontconfig's monospace font, else a couple of
/// well-known paths.
fn primary_font(fontconfig: &[Fallback]) -> Result<FontFile> {
    if let Ok(path) = std::env::var("OWLTERM_FONT") {
        return Ok(FontFile {
            path: path.into(),
            index: 0,
        });
    }
    if let Some(best) = fontconfig.first() {
        return Ok(best.file.clone());
    }
    for p in [
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    ] {
        if std::path::Path::new(p).is_file() {
            return Ok(FontFile {
                path: p.into(),
                index: 0,
            });
        }
    }
    bail!("no monospace font found; set OWLTERM_FONT to a .ttf/.otf file")
}

/// fontconfig's fonts for `monospace`, best match first, each with the
/// characters it covers. One fc-match call; empty if fontconfig is missing.
fn fontconfig_fallbacks() -> Vec<Fallback> {
    let Ok(out) = std::process::Command::new("fc-match")
        .args(["-s", "-f", "%{file}\t%{index}\t%{charset}\n", "monospace"])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let path = PathBuf::from(fields.next()?);
            let index = fields.next()?.parse().ok()?;
            let coverage = parse_charset(fields.next()?);
            Some(Fallback {
                file: FontFile { path, index },
                coverage,
                face: None,
            })
        })
        .collect()
}

/// Parses fontconfig's charset format: hex code points and ranges, like
/// `20-7e a0 a2-ac`.
fn parse_charset(charset: &str) -> Vec<(u32, u32)> {
    let hex = |s: &str| u32::from_str_radix(s, 16).ok();
    let mut ranges: Vec<(u32, u32)> = charset
        .split_whitespace()
        .filter_map(|r| match r.split_once('-') {
            Some((lo, hi)) => Some((hex(lo)?, hex(hi)?)),
            None => hex(r).map(|c| (c, c)),
        })
        .collect();
    ranges.sort_unstable();
    ranges
}

pub struct Frame<'a> {
    pub px: &'a mut [u32],
    pub width: u32,
    pub height: u32,
}

impl Frame<'_> {
    fn fill(&mut self, x: u32, y: u32, w: u32, h: u32, color: u32) {
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for row in y.min(y1)..y1 {
            let start = (row * self.width) as usize;
            self.px[start + x.min(x1) as usize..start + x1 as usize].fill(color);
        }
    }

    fn outline(&mut self, x: u32, y: u32, w: u32, h: u32, t: u32, color: u32) {
        self.fill(x, y, w, t, color);
        self.fill(x, (y + h).saturating_sub(t), w, t, color);
        self.fill(x, y, t, h, color);
        self.fill((x + w).saturating_sub(t), y, t, h, color);
    }

    /// Draws a glyph image with its top left corner at `x, y`: alpha masks
    /// in `fg`, colour bitmaps (emoji) in their own colours.
    fn image(&mut self, x: i32, y: i32, image: &Image, fg: u32) {
        let w = image.placement.width as usize;
        if w == 0 {
            return;
        }
        let at = |i: usize| (x + (i % w) as i32, y + (i / w) as i32);
        match image.content {
            Content::Mask => {
                for (i, &a) in image.data.iter().enumerate() {
                    let (px, py) = at(i);
                    self.blend(px, py, fg, a);
                }
            }
            Content::Color => {
                for (i, &[r, g, b, a]) in image.data.as_chunks::<4>().0.iter().enumerate() {
                    let (px, py) = at(i);
                    self.blend(px, py, u32::from_be_bytes([0, r, g, b]), a);
                }
            }
            // Only produced for subpixel formats, which are not requested.
            Content::SubpixelMask => {}
        }
    }

    fn blend(&mut self, x: i32, y: i32, fg: u32, alpha: u8) {
        if x < 0 || y < 0 || x as u32 >= self.width || y as u32 >= self.height || alpha == 0 {
            return;
        }
        let i = (y as u32 * self.width + x as u32) as usize;
        let bg = self.px[i];
        let a = alpha as u32;
        let mix = |s: u32| ((((fg >> s) & 0xff) * a + ((bg >> s) & 0xff) * (255 - a)) / 255) << s;
        self.px[i] = mix(16) | mix(8) | mix(0);
    }
}

/// Draws the whole window: every pane at its layout rectangle, the focused
/// one outlined, cursors on top.
pub fn draw(
    frame: &mut Frame,
    glyphs: &mut Glyphs,
    layout: Option<&Layout>,
    screens: &HashMap<PaneId, Screen>,
) {
    frame.px.fill(WINDOW_BG);
    let Some(layout) = layout else { return };
    let (cw, ch) = (glyphs.cell_w, glyphs.cell_h);
    for rect in &layout.panes {
        let focused = layout.focused == Some(rect.id);
        let (x0, y0) = (PAD + rect.x as u32 * cw, PAD + rect.y as u32 * ch);
        let (w, h) = (rect.cols as u32 * cw, rect.rows as u32 * ch);
        if layout.panes.len() > 1 {
            let color = if focused { ACCENT } else { INACTIVE_BORDER };
            frame.outline(
                x0.saturating_sub(2),
                y0.saturating_sub(2),
                w + 4,
                h + 4,
                2,
                color,
            );
        }
        let Some(screen) = screens.get(&rect.id) else {
            continue;
        };
        let cols = screen.cols.min(rect.cols) as u32;
        let rows = screen.rows.min(rect.rows) as u32;
        let stride = screen.cols as usize;

        for r in 0..rows {
            for c in 0..cols {
                let cell = &screen.cells[r as usize * stride + c as usize];
                frame.fill(x0 + c * cw, y0 + r * ch, cw, ch, cell.bg);
            }
        }
        for r in 0..rows {
            for c in 0..cols {
                let cell = screen.cells[r as usize * stride + c as usize];
                let (cx, cy) = (x0 + c * cw, y0 + r * ch);
                let cursor_here = focused && screen.cursor == Some((c as u16, r as u16));
                let fg = if cursor_here {
                    frame.fill(cx, cy, cw, ch, cell.fg);
                    cell.bg
                } else {
                    cell.fg
                };
                if cell.ch != ' ' {
                    let ascent = glyphs.ascent;
                    if let Some(image) = glyphs.glyph(cell.ch) {
                        // placement.top is measured up from the baseline.
                        let gx = cx as i32 + image.placement.left;
                        let gy = cy as i32 + ascent - image.placement.top;
                        frame.image(gx, gy, image, fg);
                    }
                }
                if cell.flags & FLAG_UNDERLINE != 0 {
                    frame.fill(cx, cy + ch - 2, cw, 1, fg);
                }
            }
        }
        if !focused
            && let Some((c, r)) = screen.cursor
            && (c as u32) < cols
            && (r as u32) < rows
        {
            frame.outline(x0 + c as u32 * cw, y0 + r as u32 * ch, cw, ch, 1, 0x808080);
        }
    }
}

/// Grid size in cells that fits a window of `width x height` pixels.
pub fn grid_size(glyphs: &Glyphs, width: u32, height: u32) -> (u16, u16) {
    let cols = width.saturating_sub(2 * PAD) / glyphs.cell_w;
    let rows = height.saturating_sub(2 * PAD) / glyphs.cell_h;
    (cols.max(2) as u16, rows.max(2) as u16)
}

pub fn write_ppm(path: &std::path::Path, frame: &Frame) -> Result<()> {
    let mut out = format!("P6\n{} {}\n255\n", frame.width, frame.height).into_bytes();
    for &p in frame.px.iter() {
        out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]);
    }
    std::fs::write(path, out).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charset_coverage() {
        let fallback = Fallback {
            file: FontFile {
                path: PathBuf::new(),
                index: 0,
            },
            coverage: parse_charset("20-7e a0 2800-28ff 1f600-1f64f"),
            face: None,
        };
        for ch in ['a', ' ', '~', '\u{a0}', '⠋', '😀'] {
            assert!(fallback.covers(ch), "{ch:?}");
        }
        for ch in ['\u{1f}', '\u{7f}', '\u{a1}', '中', '\u{1f650}'] {
            assert!(!fallback.covers(ch), "{ch:?}");
        }
    }
}
