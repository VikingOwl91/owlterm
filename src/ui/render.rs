//! CPU renderer: cell grid into an XRGB pixel buffer, glyphs via swash.

use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use anyhow::{Context, Result, bail};
use swash::scale::image::{Content, Image};
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::{Angle, Transform};
use swash::{CacheKey, FontRef};

use super::links::Cells;
use crate::palette::Palette;
use crate::proto::{
    CursorShape, FLAG_BOLD, FLAG_ITALIC, FLAG_WIDE, Layout, MODE_VI, PaneId, PaneRect, Screen,
    SpanKind, Underline,
};

/// Space around the grid, in logical pixels, unless configured.
pub const PADDING: u32 = 4;
/// Around and between the panes, unless a background is configured.
pub const WINDOW_BG: u32 = 0x101010;
/// The focused pane's dividers: 4.8:1 on the default background, but
/// only 1.5:1 beside the others, so they are twice as thick as well.
const ACCENT: u32 = 0x5f87d7;
/// Other dividers: over 3:1 on the default and the window background.
const DIVIDER: u32 = 0x6c6c6c;
/// The banner: black on amber, 12.6:1.
const BANNER_FG: u32 = 0x000000;
const BANNER_BG: u32 = 0xf4bf75;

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

/// A rectangle in buffer pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// How a window looks, whatever it shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look {
    /// Space around the panes, in buffer pixels.
    pub pad: u32,
    /// Around and between the panes.
    pub window_bg: u32,
    pub palette: Palette,
    /// Of the window background and default cell backgrounds; text,
    /// cursor and coloured backgrounds stay opaque.
    pub alpha: u8,
    /// Unless the program chose one.
    pub cursor: CursorShape,
    /// How panes on another machine are marked, if at all.
    pub mark: Option<Mark>,
}

/// The mark of a pane that runs on another machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    /// A label in the pane's top right corner: what it runs through.
    pub badge: bool,
    /// A line around the pane.
    pub frame: bool,
    pub color: u32,
}

/// The longest label of a badge, in cells: a longer host name is cut.
const MAX_BADGE: usize = 32;

/// Black or white, whichever reads better on `color`: at least 4.5:1.
fn text_on(color: u32) -> u32 {
    let linear = |shift: u32| {
        let c = f64::from((color >> shift) & 0xff) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * linear(16) + 0.7152 * linear(8) + 0.0722 * linear(0);
    // Where black and white contrast alike.
    if luminance > 0.179 {
        0x000000
    } else {
        0xffffff
    }
}

/// The row a pane's badge is on: the first, or the second while the
/// daemon's scroll marker has that corner.
fn badge_row(screen: &Screen) -> u32 {
    let marker = screen.offset > 0 || screen.modes & MODE_VI != 0;
    u32::from(marker && screen.rows > 1)
}

/// What changes without a new screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overlay {
    /// The cursor, off while blinking.
    pub visible: bool,
    /// The window has the keyboard: else every cursor is hollow.
    pub focused: bool,
    /// The link under the pointer: its pane, rows and columns.
    pub hover: Option<(PaneId, Cells)>,
    /// The panes that run on another machine, and through what.
    pub remote: Vec<(PaneId, String)>,
}

impl Overlay {
    /// What `pane` runs through, if on another machine.
    fn remote(&self, pane: PaneId) -> Option<&str> {
        self.remote
            .iter()
            .find(|(p, _)| *p == pane)
            .map(|(_, through)| through.as_str())
    }

    /// The columns of `row` in `pane` the pointer's link covers.
    fn hovered(&self, pane: PaneId, row: u16) -> impl Iterator<Item = &Range<u16>> {
        self.hover
            .iter()
            .filter(move |(p, _)| *p == pane)
            .flat_map(|(_, cells)| cells)
            .filter(move |(r, _)| *r == row)
            .map(|(_, cols)| cols)
    }
}

/// What is on the canvas, to redraw only what changes.
struct Drawn {
    layout: Layout,
    screens: HashMap<PaneId, Screen>,
    look: Look,
    cell: (u32, u32),
    banner: Option<String>,
    overlay: Overlay,
}

/// The window's pixels (premultiplied 0xAARRGGBB) and what they show.
#[derive(Default)]
pub struct Canvas {
    pub px: Vec<u32>,
    pub width: u32,
    pub height: u32,
    drawn: Option<Drawn>,
}

impl Canvas {
    /// Sizes the canvas; a new size needs a full redraw.
    pub fn resize(&mut self, width: u32, height: u32) {
        if (width, height) != (self.width, self.height) {
            (self.width, self.height) = (width, height);
            self.px.resize((width * height) as usize, 0);
            self.drawn = None;
        }
    }

    /// Makes the next draw a full one, as after a font change.
    pub fn invalidate(&mut self) {
        self.drawn = None;
    }

    /// Draws the window: every pane at its layout rectangle, the focused
    /// one outlined, cursors on top. Only rows that changed since the last
    /// draw are drawn again, unless the layout or the look changed.
    /// Returns the damaged areas.
    pub fn draw(
        &mut self,
        glyphs: &mut Glyphs,
        look: &Look,
        layout: Option<&Layout>,
        screens: &HashMap<PaneId, Screen>,
        banner: Option<&str>,
        overlay: &Overlay,
    ) -> Vec<Rect> {
        let Look {
            pad,
            window_bg,
            alpha,
            ..
        } = *look;
        let background = premultiply(window_bg, alpha);
        let cell = (glyphs.cell_w, glyphs.cell_h);
        let Some(layout) = layout else {
            self.px.fill(background);
            self.drawn = None;
            return vec![self.full()];
        };
        let previous = self.drawn.take().filter(|d| {
            d.layout == *layout
                && d.look == *look
                && d.cell == cell
                && d.banner.as_deref() == banner
        });
        let mut damage = Vec::new();
        let everything = previous.is_none();
        if everything {
            self.px.fill(background);
            damage.push(self.full());
        }
        let cursor_changed = previous.as_ref().is_some_and(|d| {
            (d.overlay.visible, d.overlay.focused) != (overlay.visible, overlay.focused)
        });
        // The banner has its own line: the panes start below it.
        let top = banner.map_or(0, |_| banner_height(glyphs));
        let mut frame = Frame {
            px: &mut self.px,
            width: self.width,
            height: self.height,
            clip: Rect {
                x: 0,
                y: 0,
                w: self.width,
                h: self.height,
            },
        };
        let (cw, ch) = cell;
        let line = glyphs.px(1);
        if everything {
            frame.clip = frame.full();
            // The focused pane's edges last, over the others.
            let mut panes: Vec<_> = layout.panes.iter().collect();
            panes.sort_by_key(|r| layout.focused == Some(r.id));
            for rect in panes {
                // Twice as thick as well: a colour alone tells little
                // to who sees it badly.
                let (thick, color) = if layout.focused == Some(rect.id) {
                    (2 * line, ACCENT)
                } else {
                    (line, DIVIDER)
                };
                dividers(
                    &mut frame,
                    rect,
                    layout,
                    (pad, top + pad),
                    cell,
                    thick,
                    color,
                );
            }
        }
        for rect in &layout.panes {
            let focused = layout.focused == Some(rect.id);
            let (x0, y0) = (pad + rect.x as u32 * cw, top + pad + rect.y as u32 * ch);
            let Some(screen) = screens.get(&rect.id) else {
                continue;
            };
            let old = previous.as_ref().and_then(|d| d.screens.get(&rect.id));
            let pane = Pane {
                screen,
                palette: &look.palette,
                defaults: look.palette.defaults(screen),
                alpha,
                x0,
                y0,
                cols: screen.cols.min(rect.cols) as u32,
                rows: screen.rows.min(rect.rows) as u32,
                active: focused && overlay.focused,
                cursor_visible: overlay.visible,
                shape: look.cursor,
                overlay,
                mark: look.mark.zip(overlay.remote(rect.id)),
            };
            // The mark lies over every row, and the badge moves with the
            // scroll marker.
            let remote_changed = previous
                .as_ref()
                .is_some_and(|d| d.overlay.remote(rect.id) != overlay.remote(rect.id));
            let badge_moved = old.is_some_and(|o| badge_row(o) != badge_row(screen));
            let cursor_row = |r: u32| screen.cursor.is_some_and(|k| u32::from(k.row) == r);
            let hover_changed = |r: u16| {
                previous.as_ref().is_some_and(|d| {
                    d.overlay
                        .hovered(rect.id, r)
                        .ne(overlay.hovered(rect.id, r))
                })
            };
            // A changed row also changes what its glyphs overhang into
            // the rows next to it.
            let changed: Vec<bool> = (0..pane.rows)
                .map(|r| {
                    row_changed(old, screen, r as u16)
                        || remote_changed
                        || (badge_moved && r < 2)
                        || (cursor_changed && cursor_row(r))
                        || hover_changed(r as u16)
                })
                .collect();
            for r in 0..pane.rows {
                let near = r.saturating_sub(1) as usize..=(r as usize + 1).min(changed.len() - 1);
                if !changed[near].contains(&true) {
                    continue;
                }
                let band = Rect {
                    x: x0,
                    y: y0 + r * ch,
                    w: pane.cols * cw,
                    h: ch,
                };
                frame.clip = band;
                pane.draw_band(&mut frame, glyphs, r, line);
                damage.push(band);
            }
        }
        // Only a full redraw reaches it: pane rows end below it.
        if let Some(text) = banner
            && everything
        {
            let band = banner_rect(glyphs, self.width);
            frame.clip = band;
            frame.fill(band.x, band.y, band.w, band.h, BANNER_BG);
            let margin = glyphs.px(BANNER_MARGIN);
            let cells = (band.w.saturating_sub(2 * margin) / cw) as usize;
            let text = banner_line(text, cells);
            draw_line(&mut frame, glyphs, margin, margin, &text, BANNER_FG);
            damage.push(band);
        }
        self.drawn = Some(Drawn {
            layout: layout.clone(),
            screens: screens.clone(),
            look: *look,
            cell,
            banner: banner.map(str::to_owned),
            overlay: overlay.clone(),
        });
        if everything {
            damage.truncate(1);
        }
        damage
    }

    fn full(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            w: self.width,
            h: self.height,
        }
    }
}

/// An underline `t` thick along the bottom of a cell `w` wide, `bottom`
/// the first row below it. Patterns follow the canvas column, so they run
/// on across cells.
fn draw_underline(
    frame: &mut Frame,
    style: Underline,
    (x0, bottom): (u32, u32),
    w: u32,
    t: u32,
    color: u32,
) {
    let y = bottom - 2 * t;
    let columns = x0..x0 + w;
    match style {
        Underline::None => {}
        Underline::Single => frame.fill(x0, y, w, t, color),
        Underline::Double => {
            frame.fill(x0, y + t, w, t, color);
            frame.fill(x0, y - t, w, t, color);
        }
        Underline::Dotted => {
            for x in columns.filter(|x| (x / t).is_multiple_of(2)) {
                frame.fill(x, y, 1, t, color);
            }
        }
        Underline::Dashed => {
            for x in columns.filter(|x| (x / (3 * t)).is_multiple_of(2)) {
                frame.fill(x, y, 1, t, color);
            }
        }
        Underline::Curly => {
            // One wave every 4 strokes, from y - t to y + t.
            let period = 8 * t;
            let height = |x: u32| {
                let phase = (x % period) as f32 / period as f32 * std::f32::consts::TAU;
                (phase.sin() * t as f32).round() as i32
            };
            for x in columns {
                // Joined to the column before, so steep parts have no gaps.
                let (a, b) = (height(x), height(x.wrapping_sub(1)));
                let top = (y as i32 - a.max(b)).max(0) as u32;
                let h = (a - b).unsigned_abs() + t;
                frame.fill(x, top, 1, h, color);
            }
        }
    }
}

/// Lines `t` thick through the middle of the gap cells around `rect`,
/// long enough to meet the lines of the panes beyond.
fn dividers(
    frame: &mut Frame,
    rect: &PaneRect,
    layout: &Layout,
    (ox, oy): (u32, u32),
    (cw, ch): (u32, u32),
    t: u32,
    color: u32,
) {
    let left = rect.x > 0;
    let right = rect.x + rect.cols < layout.cols;
    let up = rect.y > 0;
    let down = rect.y + rect.rows < layout.rows;
    let x0 = ox + u32::from(rect.x) * cw;
    let x1 = x0 + u32::from(rect.cols) * cw;
    let y0 = oy + u32::from(rect.y) * ch;
    let y1 = y0 + u32::from(rect.rows) * ch;
    // The line in a gap cell, the same from either side of the gap.
    let (mx, my) = ((cw - t) / 2, (ch - t) / 2);
    // Used only where there is a gap, so a pane at the edge saturates.
    let (lx, rx) = ((x0 + mx).saturating_sub(cw), x1 + mx);
    let (uy, dy) = ((y0 + my).saturating_sub(ch), y1 + my);
    let from_x = if left { lx } else { x0 };
    let to_x = if right { rx + t } else { x1 };
    let from_y = if up { uy } else { y0 };
    let to_y = if down { dy + t } else { y1 };
    if left {
        frame.fill(lx, from_y, t, to_y - from_y, color);
    }
    if right {
        frame.fill(rx, from_y, t, to_y - from_y, color);
    }
    if up {
        frame.fill(from_x, uy, to_x - from_x, t, color);
    }
    if down {
        frame.fill(from_x, dy, to_x - from_x, t, color);
    }
}

/// Space around the banner's line, in logical pixels.
const BANNER_MARGIN: u32 = 3;
const BANNER_HINT: &str = " · click or Ctrl+Shift+Esc to dismiss";
const BANNER_HINT_SHORT: &str = " · Ctrl+Shift+Esc";
/// Cells a cut message keeps before the hint goes: enough for a config
/// error's line number.
const BANNER_MESSAGE_MIN: usize = 30;

/// The banner's text in `cells`: the message, and how to dismiss it as far
/// as that leaves the message readable.
fn banner_line(message: &str, cells: usize) -> String {
    let len = message.chars().count();
    let full = BANNER_HINT.chars().count();
    let short = BANNER_HINT_SHORT.chars().count();
    if len + full <= cells {
        format!("{message}{BANNER_HINT}")
    } else if cells >= BANNER_MESSAGE_MIN + short {
        format!("{}{BANNER_HINT_SHORT}", fit(message, cells - short))
    } else {
        fit(message, cells)
    }
}

/// The banner's height in buffer pixels.
pub fn banner_height(glyphs: &Glyphs) -> u32 {
    glyphs.cell_h + 2 * glyphs.px(BANNER_MARGIN)
}

/// Where the banner goes: a line across the top of the window.
fn banner_rect(glyphs: &Glyphs, width: u32) -> Rect {
    Rect {
        x: 0,
        y: 0,
        w: width,
        h: banner_height(glyphs),
    }
}

/// `text` cut to `cells` characters, with an ellipsis if it was longer.
fn fit(text: &str, cells: usize) -> String {
    if text.chars().count() <= cells {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(cells.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// One line of text, its top left at `x, y`, on what is already there.
fn draw_line(frame: &mut Frame, glyphs: &mut Glyphs, x: u32, y: u32, text: &str, fg: u32) {
    let (ascent, cw) = (glyphs.ascent, glyphs.cell_w);
    for (i, ch) in text.chars().enumerate() {
        if let Some(image) = glyphs.glyph(ch, 0) {
            let gx = (x + i as u32 * cw) as i32 + image.placement.left;
            let gy = y as i32 + ascent - image.placement.top;
            frame.image(gx, gy, image, fg);
        }
    }
}

/// Whether row `r` must be drawn again: no earlier screen of this size or
/// with other colours, other cells or spans, other selected cells, or the
/// cursor left or entered it.
fn row_changed(old: Option<&Screen>, new: &Screen, r: u16) -> bool {
    let Some(old) = old.filter(|o| {
        (o.cols, o.rows, o.fg, o.bg, o.cursor_color)
            == (new.cols, new.rows, new.fg, new.bg, new.cursor_color)
    }) else {
        return true;
    };
    let cols = new.cols as usize;
    let range = r as usize * cols..(r as usize + 1) * cols;
    let on_row = |s: &Screen| s.cursor.is_some_and(|c| c.row == r);
    let spans = |s: &Screen| {
        s.spans
            .iter()
            .filter(|s| s.row == r)
            .copied()
            .collect::<Vec<_>>()
    };
    old.cells[range.clone()] != new.cells[range]
        || (old.cursor != new.cursor && (on_row(old) || on_row(new)))
        || selected_columns(old, r) != selected_columns(new, r)
        || spans(old) != spans(new)
}

/// The selected columns of row `r`, first and last.
fn selected_columns(screen: &Screen, r: u16) -> Option<(u16, u16)> {
    let line = i32::from(r) - screen.offset as i32;
    screen.selection?.columns(line, screen.cols)
}

/// A pane's screen at its place in the window.
struct Pane<'a> {
    screen: &'a Screen,
    palette: &'a Palette,
    /// The screen's default foreground and background.
    defaults: (u32, u32),
    /// Of the default background.
    alpha: u8,
    x0: u32,
    y0: u32,
    cols: u32,
    rows: u32,
    /// The pane and the window have the focus: the cursor is solid.
    active: bool,
    /// Off while blinking.
    cursor_visible: bool,
    /// Unless the program chose one.
    shape: CursorShape,
    overlay: &'a Overlay,
    /// It runs on another machine: how to mark that, and through what.
    mark: Option<(Mark, &'a str)>,
}

impl Pane<'_> {
    /// Cell `c` of row `r`, and its colours as drawn.
    fn cell(&self, r: u32, c: u32) -> (&crate::proto::Cell, (u32, u32)) {
        let cell = &self.screen.cells[r as usize * self.screen.cols as usize + c as usize];
        let selected = selected_columns(self.screen, r as u16)
            .is_some_and(|(first, last)| (first..=last).contains(&(c as u16)));
        (cell, self.palette.cell(cell, self.defaults, selected))
    }

    /// Draws row `r`'s band: its backgrounds, then the glyphs of the rows
    /// around it as well, as tall or italic glyphs reach across the line.
    fn draw_band(&self, frame: &mut Frame, glyphs: &mut Glyphs, r: u32, line: u32) {
        let (cw, ch) = (glyphs.cell_w, glyphs.cell_h);
        for c in 0..self.cols {
            let (_, (_, bg)) = self.cell(r, c);
            let alpha = if bg == self.defaults.1 {
                self.alpha
            } else {
                255
            };
            frame.fill_alpha(self.x0 + c * cw, self.y0 + r * ch, cw, ch, bg, alpha);
        }
        for row in r.saturating_sub(1)..(r + 2).min(self.rows) {
            self.draw_text(frame, glyphs, row, line);
        }
        if !self.active
            && let Some(cursor) = self.screen.cursor
            && (cursor.col as u32) < self.cols
            && cursor.row as u32 == r
        {
            frame.outline(
                self.x0 + cursor.col as u32 * cw,
                self.y0 + r * ch,
                cw,
                ch,
                line,
                0x808080,
            );
        }
        self.draw_mark(frame, glyphs, r, line);
    }

    /// The part of the pane's mark in row `r`'s band, over the text.
    fn draw_mark(&self, frame: &mut Frame, glyphs: &mut Glyphs, r: u32, line: u32) {
        let Some((mark, through)) = self.mark else {
            return;
        };
        let (cw, ch) = (glyphs.cell_w, glyphs.cell_h);
        // A cell of margin on each side of the label.
        let room = (self.cols as usize).saturating_sub(2).min(MAX_BADGE);
        if mark.badge && r == badge_row(self.screen) && room > 0 {
            let label = fit(through, room);
            let cells = label.chars().count() as u32 + 2;
            let (x, y) = (self.x0 + (self.cols - cells) * cw, self.y0 + r * ch);
            frame.fill(x, y, cells * cw, ch, mark.color);
            draw_line(frame, glyphs, x + cw, y, &label, text_on(mark.color));
        }
        if mark.frame {
            let (w, h) = (self.cols * cw, self.rows * ch);
            frame.outline(self.x0, self.y0, w, h, 2 * line, mark.color);
        }
    }

    /// The cursor block, glyphs and underlines of row `r`.
    fn draw_text(&self, frame: &mut Frame, glyphs: &mut Glyphs, r: u32, line: u32) {
        let (cw, ch) = (glyphs.cell_w, glyphs.cell_h);
        // SGR 58 colours in this row.
        let underline_colors: Vec<_> = self
            .screen
            .spans
            .iter()
            .filter(|s| u32::from(s.row) == r)
            .filter_map(|s| match s.kind {
                SpanKind::UnderlineColor(color) => Some((s.start..s.end, color)),
                SpanKind::Link(_) => None,
            })
            .collect();
        for c in 0..self.cols {
            let (cell, (fg, bg)) = self.cell(r, c);
            let (cx, cy) = (self.x0 + c * cw, self.y0 + r * ch);
            let shape = self
                .screen
                .cursor
                .filter(|k| (k.col, k.row) == (c as u16, r as u16))
                .filter(|_| self.active && self.cursor_visible)
                .map(|k| k.shape.unwrap_or(self.shape));
            let color = self.screen.cursor_color.unwrap_or(fg);
            // A cursor on a wide character covers both its cells.
            let width = if cell.flags & FLAG_WIDE != 0 {
                2 * cw
            } else {
                cw
            };
            let bar = glyphs.px(2);
            let fg = if shape == Some(CursorShape::Block) {
                frame.fill(cx, cy, width, ch, color);
                bg
            } else {
                fg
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
            let underline = cell.underline();
            if underline != Underline::None {
                let color = underline_colors
                    .iter()
                    .find(|(cols, _)| cols.contains(&(c as u16)))
                    .map_or(fg, |&(_, color)| self.palette.color(color, self.defaults));
                draw_underline(frame, underline, (cx, cy + ch), cw, line, color);
            }
            // The link under the pointer, in the text's colour.
            if self
                .overlay
                .hovered(self.screen.pane, r as u16)
                .any(|cols| cols.contains(&(c as u16)))
            {
                frame.fill(cx, cy + ch - 2 * line, cw, line, fg);
            }
            match shape {
                Some(CursorShape::Beam) => frame.fill(cx, cy, bar, ch, color),
                Some(CursorShape::Underline) => frame.fill(cx, cy + ch - bar, width, bar, color),
                Some(CursorShape::Block) | None => {}
            }
        }
    }
}

/// Drawing into the canvas, limited to `clip`.
struct Frame<'a> {
    px: &'a mut [u32],
    width: u32,
    height: u32,
    clip: Rect,
}

impl Frame<'_> {
    fn full(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            w: self.width,
            h: self.height,
        }
    }

    fn fill(&mut self, x: u32, y: u32, w: u32, h: u32, color: u32) {
        self.fill_alpha(x, y, w, h, color, 255);
    }

    fn fill_alpha(&mut self, x: u32, y: u32, w: u32, h: u32, color: u32, alpha: u8) {
        let color = premultiply(color, alpha);
        let Rect {
            x: cx,
            y: cy,
            w: cw,
            h: ch,
        } = self.clip;
        let x0 = x.max(cx);
        let y0 = y.max(cy);
        let x1 = (x + w).min(cx + cw).min(self.width);
        let y1 = (y + h).min(cy + ch).min(self.height);
        if x0 >= x1 {
            return;
        }
        for row in y0..y1 {
            let start = (row * self.width) as usize;
            self.px[start + x0 as usize..start + x1 as usize].fill(color);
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
        let c = self.clip;
        if x < c.x as i32
            || y < c.y as i32
            || x >= (c.x + c.w).min(self.width) as i32
            || y >= (c.y + c.h).min(self.height) as i32
            || alpha == 0
        {
            return;
        }
        let i = (y as u32 * self.width + x as u32) as usize;
        // Opaque text over a premultiplied pixel: no dark edges where the
        // background shows through.
        let (fg, dst, a) = (OPAQUE | fg, self.px[i], alpha as u32);
        let mix = |s: u32| ((((fg >> s) & 0xff) * a + ((dst >> s) & 0xff) * (255 - a)) / 255) << s;
        self.px[i] = mix(24) | mix(16) | mix(8) | mix(0);
    }
}

const OPAQUE: u32 = 0xff00_0000;

/// 0xRRGGBB at `alpha` as a premultiplied 0xAARRGGBB pixel.
fn premultiply(color: u32, alpha: u8) -> u32 {
    let a = u32::from(alpha);
    let channel = |s: u32| (((color >> s) & 0xff) * a / 255) << s;
    a << 24 | channel(16) | channel(8) | channel(0)
}

/// Grid size in cells that fits a buffer of `width x height` pixels with
/// `pad` pixels around it.
pub fn grid_size(glyphs: &Glyphs, pad: u32, top: u32, width: u32, height: u32) -> (u16, u16) {
    let cols = width.saturating_sub(2 * pad) / glyphs.cell_w;
    let rows = height.saturating_sub(2 * pad + top) / glyphs.cell_h;
    (cols.max(2) as u16, rows.max(2) as u16)
}

pub fn write_ppm(path: &std::path::Path, canvas: &Canvas) -> Result<()> {
    let mut out = format!("P6\n{} {}\n255\n", canvas.width, canvas.height).into_bytes();
    for &p in canvas.px.iter() {
        out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]);
    }
    std::fs::write(path, out).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{self, Cell, Color};

    const ON: Overlay = Overlay {
        visible: true,
        focused: true,
        hover: None,
        remote: Vec::new(),
    };

    fn screen(pane: PaneId, lines: &[&str], cursor: (u16, u16)) -> Screen {
        let (cols, rows) = (12u16, lines.len() as u16);
        let mut cells = Vec::new();
        for (r, line) in lines.iter().enumerate() {
            let mut chars = line.chars();
            for c in 0..cols {
                let mut cell = Cell {
                    ch: chars.next().unwrap_or(' '),
                    fg: Color::Fg,
                    bg: if (r + c as usize).is_multiple_of(5) {
                        Color::Rgb(0x334455)
                    } else {
                        Color::Bg
                    },
                    flags: [0, FLAG_BOLD, FLAG_ITALIC, 0][(r + c as usize) % 4],
                };
                if (r + c as usize) % 4 == 3 {
                    cell.set_underline(Underline::Single);
                }
                cells.push(cell);
            }
        }
        Screen {
            pane,
            cols,
            rows,
            cells,
            wrapped: vec![false; rows as usize],
            cursor: Some(proto::Cursor {
                col: cursor.0,
                row: cursor.1,
                shape: None,
                blink: None,
            }),
            title: String::new(),
            offset: 0,
            history: 0,
            modes: 0,
            fg: None,
            bg: None,
            cursor_color: None,
            selection: None,
            spans: Vec::new(),
            links: Vec::new(),
        }
    }

    #[test]
    fn partial_redraw_matches_a_full_one() {
        let Ok(mut glyphs) = Glyphs::load(16.0, None) else {
            return eprintln!("no font, skipped");
        };
        let layout = Layout {
            cols: 25,
            rows: 4,
            focused: Some(1),
            panes: vec![
                PaneRect {
                    id: 1,
                    x: 0,
                    y: 0,
                    cols: 12,
                    rows: 4,
                },
                PaneRect {
                    id: 2,
                    x: 13,
                    y: 0,
                    cols: 12,
                    rows: 4,
                },
            ],
        };
        // 𝄞 and ﷽ reach into the rows above and below theirs.
        let before = HashMap::from([
            (
                1,
                screen(1, &["Ågjpqy_ÉÖ⌠", "f𝄞ff", "⌡|g﷽jy", "plain"], (3, 1)),
            ),
            (2, screen(2, &["other", "pane", "", "x"], (0, 3))),
        ]);
        let after = HashMap::from([
            (
                1,
                screen(1, &["Ågjpqy_ÉÖ⌠", "", "⌡|g﷽jy", "Éplain"], (5, 3)),
            ),
            (2, screen(2, &["other", "pane", "", "x"], (0, 3))),
        ]);
        let (w, h) = (400, 120);
        let look = Look {
            pad: 4,
            window_bg: WINDOW_BG,
            palette: Palette::default(),
            alpha: 255,
            cursor: CursorShape::Block,
            mark: None,
        };
        let mut partial = Canvas::default();
        partial.resize(w, h);
        partial.draw(&mut glyphs, &look, Some(&layout), &before, None, &ON);
        let damage = partial.draw(&mut glyphs, &look, Some(&layout), &after, None, &ON);
        let mut full = Canvas::default();
        full.resize(w, h);
        full.draw(&mut glyphs, &look, Some(&layout), &after, None, &ON);
        assert!(partial.px == full.px, "partial redraw differs");
        // Rows 0-3 of pane 1 only: 1 and 3 changed, 0 and 2 are next to them.
        assert_eq!(damage.len(), 4);
        assert!(damage.iter().all(|r| r.x == 4 && r.w == 12 * glyphs.cell_w));
        // Nothing changed: nothing drawn.
        assert!(
            partial
                .draw(&mut glyphs, &look, Some(&layout), &after, None, &ON)
                .is_empty()
        );
        // A banner covers the top and leaves nothing behind once dismissed.
        let banner = Some("config.toml line 3: unknown field `famliy`");
        partial.draw(&mut glyphs, &look, Some(&layout), &after, banner, &ON);
        let band = banner_rect(&glyphs, w);
        let top = (band.h - 1) as usize * w as usize;
        let banner_px = OPAQUE | BANNER_BG;
        assert!(partial.px[..w as usize].iter().all(|&p| p == banner_px));
        assert!(partial.px[top..top + w as usize].contains(&banner_px));
        assert!(partial.px[..top].iter().any(|&p| p != banner_px));
        partial.draw(&mut glyphs, &look, Some(&layout), &after, None, &ON);
        assert!(partial.px == full.px, "the dismissed banner left a trace");
    }

    #[test]
    fn a_remote_pane_is_marked_and_the_mark_goes_with_it() {
        let Ok(mut glyphs) = Glyphs::load(16.0, None) else {
            return eprintln!("no font, skipped");
        };
        let layout = Layout {
            cols: 12,
            rows: 4,
            focused: Some(1),
            panes: vec![PaneRect {
                id: 1,
                x: 0,
                y: 0,
                cols: 12,
                rows: 4,
            }],
        };
        let screens = HashMap::from([(1, screen(1, &["one", "two", "three", "four"], (0, 3)))]);
        let (cw, ch) = (glyphs.cell_w, glyphs.cell_h);
        let color = 0xff8700;
        let look = |badge, frame| Look {
            pad: 0,
            window_bg: WINDOW_BG,
            palette: Palette::default(),
            alpha: 255,
            cursor: CursorShape::Block,
            mark: Some(Mark {
                badge,
                frame,
                color,
            }),
        };
        let remote = Overlay {
            remote: vec![(1, "ssh".into())],
            ..ON
        };
        let at = |canvas: &Canvas, x: u32, y: u32| canvas.px[(y * canvas.width + x) as usize];
        let mark = OPAQUE | color;
        let mut canvas = Canvas::default();
        canvas.resize(12 * cw, 4 * ch);
        // A local pane has none, whatever the config says.
        canvas.draw(
            &mut glyphs,
            &look(true, true),
            Some(&layout),
            &screens,
            None,
            &ON,
        );
        let local = canvas.px.clone();
        assert!(!local.contains(&mark));

        // The badge: "ssh" and a cell on each side, at the end of row 0,
        // in black on the colour.
        let both = look(true, true);
        let damage = canvas.draw(&mut glyphs, &both, Some(&layout), &screens, None, &remote);
        assert_eq!(damage.len(), 4, "every row, for the frame");
        assert_eq!(at(&canvas, 7 * cw, ch / 2), mark);
        assert_ne!(at(&canvas, 7 * cw - 1, ch / 2), mark);
        let label = (0..ch).flat_map(|y| (8 * cw..11 * cw).map(move |x| (x, y)));
        assert!(label.clone().any(|(x, y)| at(&canvas, x, y) == OPAQUE));
        // The frame: two pixels on every edge.
        for (x, y) in [
            (0, 2 * ch),
            (1, 2 * ch),
            (5 * cw, 4 * ch - 1),
            (12 * cw - 2, 3 * ch),
        ] {
            assert_eq!(at(&canvas, x, y), mark, "{x},{y}");
        }
        assert_ne!(at(&canvas, 2, 2 * ch), mark);
        // Drawn row by row as it is in one go.
        let mut full = Canvas::default();
        full.resize(12 * cw, 4 * ch);
        full.draw(&mut glyphs, &both, Some(&layout), &screens, None, &remote);
        assert!(canvas.px == full.px, "partial redraw differs");

        // Scrolled back, the daemon's marker has the corner: the badge
        // is a row down, and the first row shows its text again.
        let mut scrolled = screens.clone();
        scrolled.get_mut(&1).unwrap().offset = 1;
        let badge = look(true, false);
        canvas.draw(&mut glyphs, &badge, Some(&layout), &screens, None, &remote);
        let damage = canvas.draw(&mut glyphs, &badge, Some(&layout), &scrolled, None, &remote);
        assert_eq!(
            damage.len(),
            3,
            "the rows it left and went to, and the next"
        );
        assert_ne!(at(&canvas, 7 * cw, ch / 2), mark);
        assert_eq!(at(&canvas, 7 * cw, ch + ch / 2), mark);

        // Back on this machine, nothing of the mark is left.
        canvas.draw(&mut glyphs, &both, Some(&layout), &screens, None, &remote);
        canvas.draw(&mut glyphs, &both, Some(&layout), &screens, None, &ON);
        assert!(canvas.px == local, "the mark left a trace");
        // Light text on a dark colour.
        assert_eq!(text_on(0x202060), 0xffffff);
        assert_eq!(text_on(color), 0x000000);
    }

    #[test]
    fn opacity_leaves_text_and_coloured_backgrounds_opaque() {
        let Ok(mut glyphs) = Glyphs::load(16.0, None) else {
            return eprintln!("no font, skipped");
        };
        let layout = Layout {
            cols: 12,
            rows: 1,
            focused: Some(1),
            panes: vec![PaneRect {
                id: 1,
                x: 0,
                y: 0,
                cols: 12,
                rows: 1,
            }],
        };
        // Cells 0 and 5 have a coloured background, see `screen`.
        let screens = HashMap::from([(1, screen(1, &["  █"], (11, 0)))]);
        let look = Look {
            pad: 4,
            window_bg: WINDOW_BG,
            palette: Palette::default(),
            alpha: 0x80,
            cursor: CursorShape::Block,
            mark: None,
        };
        let mut canvas = Canvas::default();
        canvas.resize(200, 40);
        canvas.draw(&mut glyphs, &look, Some(&layout), &screens, None, &ON);
        let (cw, ch) = (glyphs.cell_w, glyphs.cell_h);
        let at = |col: u32, x: u32| canvas.px[((4 + ch / 2) * 200 + 4 + col * cw + x) as usize];
        let alpha = |p: u32| p >> 24;
        assert_eq!(alpha(canvas.px[0]), 0x80, "padding");
        assert_eq!(alpha(at(3, cw / 2)), 0x80, "a default background");
        assert_eq!(alpha(at(5, 0)), 0xff, "a coloured background");
        assert_eq!(alpha(at(2, cw / 2)), 0xff, "a full block on the default");
        // Premultiplied: no channel above the alpha.
        assert!(canvas.px.iter().all(|&p| {
            let a = p >> 24;
            [16, 8, 0].iter().all(|s| (p >> s) & 0xff <= a)
        }));
    }

    #[test]
    fn cursor_shapes_and_blinking() {
        let Ok(mut glyphs) = Glyphs::load(16.0, None) else {
            return eprintln!("no font, skipped");
        };
        let layout = Layout {
            cols: 12,
            rows: 3,
            focused: Some(1),
            panes: vec![PaneRect {
                id: 1,
                x: 0,
                y: 0,
                cols: 12,
                rows: 3,
            }],
        };
        // The cursor on an empty cell with the default background.
        let screens = HashMap::from([(1, screen(1, &["", "", ""], (2, 1)))]);
        let look = |cursor| Look {
            pad: 0,
            window_bg: WINDOW_BG,
            palette: Palette::default(),
            alpha: 255,
            cursor,
            mark: None,
        };
        let (cw, ch) = (glyphs.cell_w, glyphs.cell_h);
        let draw = |glyphs: &mut Glyphs, shape, state: Overlay| {
            let mut canvas = Canvas::default();
            canvas.resize(12 * cw, 3 * ch);
            canvas.draw(glyphs, &look(shape), Some(&layout), &screens, None, &state);
            canvas
        };
        let fg = OPAQUE | Palette::default().fg;
        // At the cursor cell: its left edge, middle and bottom.
        let probe = |c: &Canvas| {
            let px = |x: u32, y: u32| c.px[((ch + y) * c.width + 2 * cw + x) as usize];
            (
                px(0, ch / 2) == fg,
                px(cw / 2, ch / 2) == fg,
                px(cw / 2, ch - 1) == fg,
            )
        };
        assert_eq!(
            probe(&draw(&mut glyphs, CursorShape::Block, ON)),
            (true, true, true)
        );
        assert_eq!(
            probe(&draw(&mut glyphs, CursorShape::Beam, ON)),
            (true, false, false)
        );
        assert_eq!(
            probe(&draw(&mut glyphs, CursorShape::Underline, ON)),
            (false, false, true)
        );
        let off = Overlay {
            visible: false,
            ..ON
        };
        let hidden = draw(&mut glyphs, CursorShape::Block, off.clone());
        assert_eq!(probe(&hidden), (false, false, false));
        // Unfocused: a hollow block, blinking or not.
        let unfocused = Overlay {
            visible: false,
            focused: false,
            hover: None,
            remote: Vec::new(),
        };
        let hollow = draw(&mut glyphs, CursorShape::Beam, unfocused);
        let edge = hollow.px[((ch + ch / 2) * hollow.width + 2 * cw) as usize];
        assert_eq!(edge, OPAQUE | 0x808080);
        assert!(!probe(&hollow).1);
        // A blink redraws the cursor's row alone, the same as a full draw.
        let mut canvas = draw(&mut glyphs, CursorShape::Block, ON);
        let damage = canvas.draw(
            &mut glyphs,
            &look(CursorShape::Block),
            Some(&layout),
            &screens,
            None,
            &off,
        );
        assert_eq!(damage.len(), 3, "the cursor's row and its neighbours");
        assert!(canvas.px == hidden.px);
    }

    #[test]
    fn dividers_meet_and_the_focused_pane_has_the_accent() {
        let Ok(mut glyphs) = Glyphs::load(16.0, None) else {
            return eprintln!("no font, skipped");
        };
        // 1 | 2
        //   | -
        //   | 3 (focused)
        let rect = |id, x, y, rows| PaneRect {
            id,
            x,
            y,
            cols: 10,
            rows,
        };
        let layout = Layout {
            cols: 21,
            rows: 3,
            focused: Some(3),
            panes: vec![rect(1, 0, 0, 3), rect(2, 11, 0, 1), rect(3, 11, 2, 1)],
        };
        let look = Look {
            pad: 0,
            window_bg: WINDOW_BG,
            palette: Palette::default(),
            alpha: 255,
            cursor: CursorShape::Block,
            mark: None,
        };
        let (cw, ch) = (glyphs.cell_w, glyphs.cell_h);
        let mut canvas = Canvas::default();
        canvas.resize(21 * cw, 3 * ch);
        canvas.draw(
            &mut glyphs,
            &look,
            Some(&layout),
            &HashMap::new(),
            None,
            &ON,
        );
        let px = |x: u32, y: u32| canvas.px[(y * canvas.width + x) as usize] & 0xff_ffff;
        // A line of the focused pane is two pixels thick, the others one:
        // the colour is not all that tells them apart.
        let (vx, hy) = (10 * cw + (cw - 2) / 2, ch + (ch - 2) / 2);
        let thin = 10 * cw + (cw - 1) / 2;
        assert_eq!(px(thin, ch / 2), DIVIDER, "between 1 and 2");
        for x in [thin - 1, thin + 1] {
            assert_eq!(px(x, ch / 2), WINDOW_BG, "x {x}: one pixel thick");
        }
        for x in [vx, vx + 1] {
            assert_eq!(px(x, 2 * ch + ch / 2), ACCENT, "between 1 and 3");
        }
        for x in [vx - 1, vx + 2] {
            assert_eq!(px(x, 2 * ch + ch / 2), WINDOW_BG, "x {x}: two pixels thick");
        }
        // 2's bottom and 3's top are one line, in the accent, reaching
        // the vertical line.
        for x in vx..21 * cw {
            assert_eq!(px(x, hy), ACCENT, "x {x}");
            assert_eq!(px(x, hy + 1), ACCENT, "x {x}");
        }
        for y in [hy - 1, hy + 2] {
            assert_eq!(px(15 * cw, y), WINDOW_BG, "y {y}: two pixels thick");
        }
        assert_eq!(px(5 * cw, hy), WINDOW_BG, "no line inside pane 1");
    }

    #[test]
    fn underline_styles_and_colours() {
        let Ok(mut glyphs) = Glyphs::load(16.0, None) else {
            return eprintln!("no font, skipped");
        };
        let styles = [
            Underline::Single,
            Underline::Double,
            Underline::Curly,
            Underline::Dotted,
            Underline::Dashed,
        ];
        let mut screen = screen(1, &[""], (0, 0));
        screen.cursor = None;
        for (c, cell) in screen.cells.iter_mut().enumerate() {
            *cell = Cell {
                ch: ' ',
                fg: Color::Fg,
                bg: Color::Bg,
                flags: 0,
            };
            if let Some(&style) = styles.get(c / 2) {
                cell.set_underline(style);
            }
        }
        // SGR 58 on the single underline.
        screen.spans.push(proto::Span {
            row: 0,
            start: 0,
            end: 2,
            kind: SpanKind::UnderlineColor(Color::Rgb(0xff0000)),
        });
        let layout = Layout {
            cols: 12,
            rows: 1,
            focused: Some(1),
            panes: vec![PaneRect {
                id: 1,
                x: 0,
                y: 0,
                cols: 12,
                rows: 1,
            }],
        };
        let look = Look {
            pad: 0,
            window_bg: WINDOW_BG,
            palette: Palette::default(),
            alpha: 255,
            cursor: CursorShape::Block,
            mark: None,
        };
        let (cw, ch) = (glyphs.cell_w, glyphs.cell_h);
        let mut canvas = Canvas::default();
        canvas.resize(12 * cw, ch);
        let screens = HashMap::from([(1, screen)]);
        canvas.draw(&mut glyphs, &look, Some(&layout), &screens, None, &ON);
        let bg = Palette::default().bg;
        // Per style, two cells wide: the rows with ink, and the colours.
        let ink = |i: u32| {
            let mut rows = std::collections::BTreeMap::<u32, Vec<bool>>::new();
            let mut colors = std::collections::BTreeSet::new();
            for y in 0..ch {
                let row: Vec<bool> = (2 * i * cw..2 * (i + 1) * cw)
                    .map(|x| canvas.px[(y * canvas.width + x) as usize] & 0xff_ffff)
                    .inspect(|&p| {
                        if p != bg {
                            colors.insert(p);
                        }
                    })
                    .map(|p| p != bg)
                    .collect();
                if row.contains(&true) {
                    rows.insert(y, row);
                }
            }
            (rows, colors)
        };
        // The lengths of the stretches with ink.
        let runs = |row: &[bool]| {
            row.split(|&on| !on)
                .map(<[bool]>::len)
                .filter(|&n| n > 0)
                .collect::<Vec<_>>()
        };
        let fg = Palette::default().fg;

        let (rows, colors) = ink(0);
        assert_eq!(rows.keys().copied().collect::<Vec<_>>(), [ch - 2], "single");
        assert!(rows[&(ch - 2)].iter().all(|&on| on));
        assert_eq!(colors.into_iter().collect::<Vec<_>>(), [0xff0000], "SGR 58");

        let (rows, colors) = ink(1);
        assert_eq!(
            rows.keys().copied().collect::<Vec<_>>(),
            [ch - 3, ch - 1],
            "double"
        );
        assert_eq!(colors.into_iter().collect::<Vec<_>>(), [fg]);

        let (rows, _) = ink(2);
        assert_eq!(
            rows.keys().copied().collect::<Vec<_>>(),
            [ch - 3, ch - 2, ch - 1],
            "curly"
        );
        // Every column has ink: the wave has no gaps.
        assert!((0..2 * cw as usize).all(|x| rows.values().any(|row| row[x])));

        let (rows, _) = ink(3);
        assert_eq!(rows.keys().copied().collect::<Vec<_>>(), [ch - 2], "dotted");
        assert!(runs(&rows[&(ch - 2)]).iter().all(|&n| n == 1));

        let (rows, _) = ink(4);
        assert_eq!(rows.keys().copied().collect::<Vec<_>>(), [ch - 2], "dashed");
        let dashes = runs(&rows[&(ch - 2)]);
        assert!(
            dashes.len() >= 2 && dashes.iter().all(|&n| n <= 3),
            "{dashes:?}"
        );
        assert!(dashes.contains(&3));
    }

    #[test]
    fn the_hovered_link_is_underlined_and_only_its_rows_redrawn() {
        let Ok(mut glyphs) = Glyphs::load(16.0, None) else {
            return eprintln!("no font, skipped");
        };
        let mut screen = screen(1, &["", "", "", "", ""], (0, 0));
        screen.cursor = None;
        screen.cells.fill(Cell {
            ch: ' ',
            fg: Color::Fg,
            bg: Color::Bg,
            flags: 0,
        });
        let layout = Layout {
            cols: 12,
            rows: 5,
            focused: Some(1),
            panes: vec![PaneRect {
                id: 1,
                x: 0,
                y: 0,
                cols: 12,
                rows: 5,
            }],
        };
        let look = Look {
            pad: 0,
            window_bg: WINDOW_BG,
            palette: Palette::default(),
            alpha: 255,
            cursor: CursorShape::Block,
            mark: None,
        };
        let (cw, ch) = (glyphs.cell_w, glyphs.cell_h);
        let screens = HashMap::from([(1, screen)]);
        let mut canvas = Canvas::default();
        canvas.resize(12 * cw, 5 * ch);
        canvas.draw(&mut glyphs, &look, Some(&layout), &screens, None, &ON);
        let plain = canvas.px.clone();
        let over = Overlay {
            hover: Some((1, vec![(0, 9..12), (1, 0..4)])),
            ..ON
        };
        let damage = canvas.draw(&mut glyphs, &look, Some(&layout), &screens, None, &over);
        // Rows 0 and 1, and row 2 for what they overhang.
        assert_eq!(damage.len(), 3);
        let fg = Palette::default().fg;
        let lit = |c: &Canvas, col: u32, row: u32| {
            c.px[((row * ch + ch - 2) * c.width + col * cw + cw / 2) as usize] & 0xff_ffff == fg
        };
        for (row, col, on) in [
            (0, 8, false),
            (0, 9, true),
            (0, 11, true),
            (1, 0, true),
            (1, 3, true),
            (1, 4, false),
        ] {
            assert_eq!(lit(&canvas, col, row), on, "row {row} col {col}");
        }
        // Off again: as before.
        canvas.draw(&mut glyphs, &look, Some(&layout), &screens, None, &ON);
        assert!(canvas.px == plain);
    }

    #[test]
    fn long_banners_are_cut_with_an_ellipsis() {
        assert_eq!(fit("short", 10), "short");
        assert_eq!(fit("0123456789", 10), "0123456789");
        assert_eq!(fit("0123456789ab", 10), "012345678…");
    }

    #[test]
    fn the_message_comes_before_the_hint() {
        let message =
            "config.toml line 4: unknown field `famliy`, expected one of `family`, `size`";
        let wide = banner_line(message, 200);
        assert!(wide.starts_with(message) && wide.ends_with(BANNER_HINT));
        // Too narrow for both: the short hint, and the line number stays.
        let narrow = banner_line(message, 55);
        assert_eq!(narrow.chars().count(), 55);
        assert!(narrow.starts_with("config.toml line 4: unknown field"));
        assert!(narrow.ends_with("… · Ctrl+Shift+Esc"), "{narrow}");
        // Narrower still: the message alone.
        assert_eq!(banner_line(message, 40), fit(message, 40));
        assert_eq!(banner_line("short", 30), "short");
    }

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
