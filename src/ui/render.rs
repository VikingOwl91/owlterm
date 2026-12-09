//! CPU renderer: cell grid into an XRGB pixel buffer, glyphs via swash.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use anyhow::{Context, Result, bail};
use swash::scale::image::{Content, Image};
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::{Angle, Transform};
use swash::{CacheKey, FontRef};

use crate::proto::{FLAG_BOLD, FLAG_ITALIC, FLAG_UNDERLINE, Layout, PaneId, Screen};

/// Space around the grid, in logical pixels, unless configured.
pub const PADDING: u32 = 4;
/// Around and between the panes, unless a background is configured.
pub const WINDOW_BG: u32 = 0x101010;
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
    family: String,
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

/// Style bits, also the index into `Glyphs::styles`.
const BOLD: u8 = 1;
const ITALIC: u8 = 2;

/// How a style is drawn: from which of `Glyphs::faces`, and which of its
/// style bits the face lacks and gets synthesized.
#[derive(Clone, Copy, Default)]
struct Style {
    face: usize,
    synthetic: u8,
}

pub struct Glyphs {
    /// The regular face first, then real bold/italic faces.
    faces: Vec<Face>,
    styles: [Style; 4],
    fallbacks: Vec<Fallback>,
    scaler: ScaleContext,
    /// Font size in buffer pixels: the configured size times the scale.
    size: f32,
    scale: f32,
    pub cell_w: u32,
    pub cell_h: u32,
    ascent: i32,
    cache: HashMap<(char, u8), Option<Image>>,
}

impl Glyphs {
    /// Loads a font family (`monospace` if none or not installed) at
    /// `size` pixels; `OWLTERM_FONT` names a font file instead.
    pub fn load(size: f32, wanted: Option<&str>) -> Result<Self> {
        let explicit = std::env::var_os("OWLTERM_FONT").map(PathBuf::from);
        // A name, never a pattern; monospace if fontconfig has no such family.
        let family = match wanted {
            Some(name) => format!("{},monospace", fc_escape(name)),
            None => "monospace".to_owned(),
        };
        let family = family.as_str();
        // Ask fontconfig everything at once; each call takes ~20 ms.
        let sorted = fc_match(
            &["-s", "-f", "%{file}\t%{index}\t%{family[0]}\t%{charset}\n"],
            family,
        );
        let styled = if explicit.is_none() {
            ["weight=bold", "slant=italic", "weight=bold:slant=italic"].map(|style| {
                fc_match(
                    &["-f", "%{file}\t%{index}\t%{family[0]}"],
                    &format!("{family}:{style}"),
                )
            })
        } else {
            [None, None, None]
        };

        let mut fallbacks: Vec<Fallback> = wait(sorted)
            .lines()
            .filter_map(|line| {
                let (file, charset) = line.rsplit_once('\t')?;
                Some(Fallback {
                    file: parse_font_file(file)?,
                    coverage: parse_charset(charset),
                    face: None,
                })
            })
            .collect();
        let regular = match explicit {
            Some(path) => FontFile {
                path,
                index: 0,
                family: String::new(),
            },
            None => primary_font(&fallbacks)?,
        };
        if let Some(name) = wanted
            && !regular.family.is_empty()
            && name != "monospace"
            && !regular.family.eq_ignore_ascii_case(name)
        {
            eprintln!(
                "owlterm: font.family {name:?} is not installed; using {:?}",
                regular.family
            );
        }
        fallbacks.retain(|f| f.file != regular);
        let styled = styled.map(|child| parse_font_file(wait(child).trim_end()));

        let mut faces = vec![Face::load(&regular.path, regular.index)?];
        let mut files = vec![regular.clone()];
        let mut styles = [Style::default(); 4];
        for bits in [BOLD, ITALIC, BOLD | ITALIC] {
            let synthesize_all = Style {
                face: 0,
                synthetic: bits,
            };
            styles[bits as usize] = match &styled[bits as usize - 1] {
                // Another family has other metrics; better fake the style.
                Some(file) if *file != regular && file.family == regular.family => {
                    // What the file really is: the style of every query
                    // that matched it (bold-italic may land on the bold face).
                    let real = [BOLD, ITALIC]
                        .into_iter()
                        .filter(|&b| styled[b as usize - 1].as_ref() == Some(file))
                        .fold(0, |acc, b| acc | b);
                    let real = if real == 0 { BOLD | ITALIC } else { real };
                    let face = match files.iter().position(|f| f == file) {
                        Some(i) => Some(i),
                        None => match Face::load(&file.path, file.index) {
                            Ok(face) => {
                                faces.push(face);
                                files.push(file.clone());
                                Some(faces.len() - 1)
                            }
                            Err(e) => {
                                eprintln!("owlterm: {e:#}");
                                None
                            }
                        },
                    };
                    match face {
                        Some(face) if real & !bits == 0 => Style {
                            face,
                            synthetic: bits & !real,
                        },
                        _ => synthesize_all,
                    }
                }
                _ => synthesize_all,
            };
        }

        let mut glyphs = Self {
            faces,
            styles,
            fallbacks,
            scaler: ScaleContext::new(),
            size: 0.0,
            scale: 0.0,
            cell_w: 0,
            cell_h: 0,
            ascent: 0,
            cache: HashMap::new(),
        };
        glyphs.set_scale(size, 1.0)?;
        Ok(glyphs)
    }

    /// Sets the font size for an output scale: glyphs are rasterised at
    /// `size * scale` pixels, so they stay sharp on HiDPI screens.
    pub fn set_scale(&mut self, size: f32, scale: f32) -> Result<()> {
        let px = size * scale;
        let font = self.faces[0].font();
        let m = font.metrics(&[]).scale(px);
        let advance = font
            .glyph_metrics(&[])
            .scale(px)
            .advance_width(font.charmap().map('M'));
        // swash reports descent as a positive distance below the baseline.
        let cell_w = advance.ceil() as u32;
        let cell_h = (m.ascent + m.descent + m.leading).ceil() as u32;
        if cell_w == 0 || cell_h == 0 {
            bail!("font size {px} gives an empty cell");
        }
        self.size = px;
        self.scale = scale;
        self.cell_w = cell_w;
        self.cell_h = cell_h;
        self.ascent = m.ascent.round() as i32;
        self.cache.clear();
        Ok(())
    }

    /// `n` logical pixels in buffer pixels, at least one.
    pub fn px(&self, n: u32) -> u32 {
        ((n as f32 * self.scale).round() as u32).max(1)
    }

    fn glyph(&mut self, ch: char, style: u8) -> Option<&Image> {
        let key = (ch, style);
        if !self.cache.contains_key(&key) {
            let image = self.render(ch, style);
            self.cache.insert(key, image);
        }
        self.cache.get(&key).and_then(Option::as_ref)
    }

    /// Renders `ch` from the style's face, else from the first fallback
    /// that has it, else the regular face's missing-glyph box. Style bits
    /// the chosen face lacks are synthesized.
    fn render(&mut self, ch: char, style: u8) -> Option<Image> {
        let Style {
            face: index,
            mut synthetic,
        } = self.styles[style as usize];
        let mut face = &self.faces[index];
        let mut id = face.font().charmap().map(ch);
        if id == 0 {
            // Fallbacks are regular faces.
            synthetic = style;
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
            if id == 0 {
                face = &self.faces[0];
            }
        }
        let font = face.font();
        let mut scaler = self.scaler.builder(font).size(self.size).build();
        let mut render = Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
        ]);
        if synthetic & BOLD != 0 {
            render.embolden(self.size / 24.0);
        }
        if synthetic & ITALIC != 0 {
            render.transform(Some(Transform::skew(
                Angle::from_degrees(12.0),
                Angle::ZERO,
            )));
        }
        render.render(&mut scaler, id)
    }
}

/// fontconfig's monospace font, else a couple of well-known paths.
fn primary_font(fontconfig: &[Fallback]) -> Result<FontFile> {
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
                family: String::new(),
            });
        }
    }
    bail!("no monospace font found; set OWLTERM_FONT to a .ttf/.otf file")
}

/// A family name for a fontconfig pattern, its delimiters escaped.
fn fc_escape(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if matches!(c, '\\' | '-' | ':' | ',') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Starts `fc-match ARGS PATTERN`; None if fontconfig is not installed.
fn fc_match(args: &[&str], pattern: &str) -> Option<Child> {
    Command::new("fc-match")
        .args(args)
        .arg(pattern)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// What a started fc-match printed, empty if it failed.
fn wait(child: Option<Child>) -> String {
    child
        .and_then(|c| c.wait_with_output().ok())
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default()
}

/// Parses `file<TAB>index<TAB>family`.
fn parse_font_file(fields: &str) -> Option<FontFile> {
    let mut fields = fields.split('\t');
    let path = PathBuf::from(fields.next().filter(|p| !p.is_empty())?);
    let index = fields.next()?.parse().ok()?;
    let family = fields.next()?.to_owned();
    Some(FontFile {
        path,
        index,
        family,
    })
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
    pad: u32,
    window_bg: u32,
    layout: Option<&Layout>,
    screens: &HashMap<PaneId, Screen>,
) {
    frame.px.fill(window_bg);
    let Some(layout) = layout else { return };
    let (cw, ch) = (glyphs.cell_w, glyphs.cell_h);
    let (border, line) = (glyphs.px(2), glyphs.px(1));
    for rect in &layout.panes {
        let focused = layout.focused == Some(rect.id);
        let (x0, y0) = (pad + rect.x as u32 * cw, pad + rect.y as u32 * ch);
        let (w, h) = (rect.cols as u32 * cw, rect.rows as u32 * ch);
        if layout.panes.len() > 1 {
            let color = if focused { ACCENT } else { INACTIVE_BORDER };
            frame.outline(
                x0.saturating_sub(border),
                y0.saturating_sub(border),
                w + 2 * border,
                h + 2 * border,
                border,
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
                    let mut style = 0;
                    if cell.flags & FLAG_BOLD != 0 {
                        style |= BOLD;
                    }
                    if cell.flags & FLAG_ITALIC != 0 {
                        style |= ITALIC;
                    }
                    if let Some(image) = glyphs.glyph(cell.ch, style) {
                        // placement.top is measured up from the baseline.
                        let gx = cx as i32 + image.placement.left;
                        let gy = cy as i32 + ascent - image.placement.top;
                        frame.image(gx, gy, image, fg);
                    }
                }
                if cell.flags & FLAG_UNDERLINE != 0 {
                    frame.fill(cx, cy + ch - 2 * line, cw, line, fg);
                }
            }
        }
        if !focused
            && let Some((c, r)) = screen.cursor
            && (c as u32) < cols
            && (r as u32) < rows
        {
            frame.outline(
                x0 + c as u32 * cw,
                y0 + r as u32 * ch,
                cw,
                ch,
                line,
                0x808080,
            );
        }
    }
}

/// Grid size in cells that fits a buffer of `width x height` pixels with
/// `pad` pixels around it.
pub fn grid_size(glyphs: &Glyphs, pad: u32, width: u32, height: u32) -> (u16, u16) {
    let cols = width.saturating_sub(2 * pad) / glyphs.cell_w;
    let rows = height.saturating_sub(2 * pad) / glyphs.cell_h;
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
                family: String::new(),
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
