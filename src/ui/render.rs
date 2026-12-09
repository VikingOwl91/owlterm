//! CPU renderer: cell grid into an XRGB pixel buffer, glyphs via fontdue.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use crate::proto::{FLAG_UNDERLINE, Layout, PaneId, Screen};

pub const PAD: u32 = 4;
const WINDOW_BG: u32 = 0x101010;
const ACCENT: u32 = 0x5f87d7;
const INACTIVE_BORDER: u32 = 0x303030;

pub struct Glyphs {
    font: fontdue::Font,
    size: f32,
    pub cell_w: u32,
    pub cell_h: u32,
    ascent: i32,
    cache: HashMap<char, (fontdue::Metrics, Vec<u8>)>,
}

impl Glyphs {
    pub fn load(size: f32) -> Result<Self> {
        let path = font_path()?;
        let bytes =
            std::fs::read(&path).with_context(|| format!("reading font {}", path.display()))?;
        let font = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())
            .map_err(|e| anyhow::anyhow!("parsing font {}: {e}", path.display()))?;
        let lm = font
            .horizontal_line_metrics(size)
            .context("font has no horizontal metrics")?;
        let cell_w = font.metrics('M', size).advance_width.ceil() as u32;
        let cell_h = (lm.ascent - lm.descent + lm.line_gap).ceil() as u32;
        if cell_w == 0 || cell_h == 0 {
            bail!("font size {size} gives an empty cell");
        }
        Ok(Self {
            font,
            size,
            cell_w,
            cell_h,
            ascent: lm.ascent.round() as i32,
            cache: HashMap::new(),
        })
    }

    fn glyph(&mut self, ch: char) -> &(fontdue::Metrics, Vec<u8>) {
        let (font, size) = (&self.font, self.size);
        self.cache
            .entry(ch)
            .or_insert_with(|| font.rasterize(ch, size))
    }
}

/// The system monospace font via fontconfig, with a couple of fallbacks.
fn font_path() -> Result<PathBuf> {
    if let Ok(path) = std::env::var("OWLTERM_FONT") {
        return Ok(path.into());
    }
    if let Ok(out) = std::process::Command::new("fc-match")
        .args(["-f", "%{file}", "monospace"])
        .output()
        && out.status.success()
    {
        let path = PathBuf::from(String::from_utf8_lossy(&out.stdout).into_owned());
        if path.is_file() {
            return Ok(path);
        }
    }
    for p in [
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    ] {
        if std::path::Path::new(p).is_file() {
            return Ok(p.into());
        }
    }
    bail!("no monospace font found; set OWLTERM_FONT to a .ttf/.otf file")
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
                    let (m, bitmap) = glyphs.glyph(cell.ch);
                    let gx = cx as i32 + m.xmin;
                    let gy = cy as i32 + ascent - (m.height as i32 + m.ymin);
                    for (i, &a) in bitmap.iter().enumerate() {
                        let (bx, by) = ((i % m.width) as i32, (i / m.width) as i32);
                        frame.blend(gx + bx, gy + by, fg, a);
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
