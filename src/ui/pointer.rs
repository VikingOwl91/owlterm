//! Pointer input: turns positions into pane cells and sends presses,
//! releases, motion and wheel steps to the daemon, which reports them to
//! the program or uses them itself. A selecting drag the window follows
//! itself: it shows the selection as it goes and tells the daemon where
//! it ended, so a remote daemon sees no message per cell.

use std::time::Duration;

use super::app::{AppCore, Platform, TimerKind};
use crate::links::{self, Cells, Link};
use crate::proto::{
    ClientMsg, GridPoint, MODE_ALT_SCREEN, MODE_MOUSE, MODE_VI, Mods, MouseAction, MouseButton,
    MouseInput, PaneId,
};
use crate::select::{self, End, Kind};

/// Presses closer together than this on one cell count as a double or
/// triple click.
const MULTI_CLICK_MS: u32 = 400;

/// Cursor shape requested from the windowing backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerShape {
    Text,
    Pointer,
}

/// Vertical scroll delta reported by the windowing backend.
#[derive(Clone, Copy, Debug)]
pub enum ScrollDelta {
    /// Whole or fractional wheel steps (negative scrolls up).
    Lines(f64),
    /// Smooth pixel distance (negative scrolls up).
    Pixels(f64),
}

/// A cell under the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pane: PaneId,
    col: u16,
    row: u16,
    right_half: bool,
}

#[derive(Default)]
pub struct Pointer {
    pos: (f64, f64),
    /// The cell last sent, so motion inside it is not sent again.
    last: Option<Cell>,
    /// The button held and the pane it was pressed in.
    held: Option<(MouseButton, PaneId)>,
    /// Time and cell of the last press, and how many clicks it counted.
    last_click: Option<(u32, Cell, u8)>,
    /// Touchpad scrolling not yet a whole line.
    scroll: f64,
    drag: Option<Drag>,
    /// A timer scrolls while a drag is past the pane's top or bottom.
    autoscroll: bool,
    /// The link under the pointer and its pane.
    hover: Option<(PaneId, Link)>,
    /// The pointer is over the window.
    inside: bool,
}

impl Pointer {
    /// Drops what it knows of panes, all gone at once: the buttons held and
    /// the clicks were theirs.
    pub fn forget(&mut self) {
        *self = Pointer {
            pos: self.pos,
            inside: self.inside,
            // Over the next screen it is looked at again.
            hover: self.hover.take(),
            // Its timer is still there, and ends by itself without a drag.
            autoscroll: self.autoscroll,
            ..Pointer::default()
        };
    }

    pub fn drag_pane(&self) -> Option<PaneId> {
        self.drag.map(|d| d.pane)
    }

    /// The cells of the link under the pointer.
    pub fn hover(&self) -> Option<(PaneId, Cells)> {
        self.hover
            .as_ref()
            .map(|(pane, link)| (*pane, link.cells.clone()))
    }
}

/// A selecting drag the window follows itself.
#[derive(Clone, Copy, Debug)]
struct Drag {
    pane: PaneId,
    kind: Kind,
    anchor: End,
    end: End,
}

impl AppCore {
    /// The cell at the pointer. While a button is held the cell is in the
    /// pane it was pressed in, clamped to that pane's edges.
    fn cell_at(&self, (x, y): (f64, f64)) -> Option<Cell> {
        let layout = self.layout.as_ref()?;
        let (cw, ch) = (f64::from(self.glyphs.cell_w), f64::from(self.glyphs.cell_h));
        // Surface coordinates are logical pixels, cells buffer pixels.
        let scale = self.scale;
        let pad = f64::from(self.pad());
        let gx = (x * scale - pad) / cw;
        let gy = (y * scale - pad - f64::from(self.top())) / ch;
        let rect = match self.pointer.held {
            Some((_, pane)) => layout.panes.iter().find(|r| r.id == pane)?,
            None => layout.panes.iter().find(|r| {
                gx >= f64::from(r.x)
                    && gx < f64::from(r.x + r.cols)
                    && gy >= f64::from(r.y)
                    && gy < f64::from(r.y + r.rows)
            })?,
        };
        let lx = (gx - f64::from(rect.x)).clamp(0.0, f64::from(rect.cols) - 0.01);
        let ly = (gy - f64::from(rect.y)).clamp(0.0, f64::from(rect.rows) - 0.01);
        Some(Cell {
            pane: rect.id,
            col: lx as u16,
            row: ly as u16,
            right_half: lx.fract() >= 0.5,
        })
    }

    /// Where `cell` is in its pane's text.
    fn text_end(&self, cell: Cell) -> Option<End> {
        let screen = self.screens.get(&cell.pane)?;
        Some(End {
            point: GridPoint {
                line: i32::from(cell.row) - screen.offset as i32,
                col: cell.col,
            },
            right: cell.right_half,
        })
    }

    /// Whether a press on `pane` selects: not when the program gets it
    /// (unless Shift is held) or in vi mode, where the daemon moves the vi
    /// cursor along.
    fn selects(&self, pane: PaneId, mods: Mods) -> bool {
        self.screens
            .get(&pane)
            .is_some_and(|s| (s.modes & MODE_MOUSE == 0 || mods.shift) && s.modes & MODE_VI == 0)
    }

    /// Shows the drag's selection; the pane's screen carries it until the
    /// daemon's next one.
    fn show_drag(&mut self, platform: &mut impl Platform) {
        let Some(drag) = self.pointer.drag else {
            return;
        };
        if let Some(screen) = self.screens.get_mut(&drag.pane) {
            screen.selection = select::range(screen, drag.kind, drag.anchor, drag.end);
            self.request_redraw(platform);
        }
    }

    /// Moves the drag's end to the pointer, as after the text scrolled.
    pub fn follow_drag(&mut self, platform: &mut impl Platform) {
        if let Some(cell) = self.cell_at(self.pointer.pos)
            && let Some(end) = self.text_end(cell)
            && let Some(drag) = &mut self.pointer.drag
        {
            drag.end = end;
        }
        self.show_drag(platform);
    }

    /// Tells the daemon where the drag's end is, before a copy.
    pub fn sync_drag(&mut self) {
        if let Some(drag) = self.pointer.drag {
            self.send(ClientMsg::SelectTo {
                pane: drag.pane,
                point: drag.end.point,
                right_half: drag.end.right,
            });
        }
    }

    fn end_drag(&mut self) {
        self.sync_drag();
        self.pointer.drag = None;
    }

    /// Rows the pointer is above (negative) or below the drag's pane.
    fn rows_outside(&self) -> i32 {
        let (Some(drag), Some(layout)) = (self.pointer.drag, &self.layout) else {
            return 0;
        };
        let Some(rect) = layout.panes.iter().find(|r| r.id == drag.pane) else {
            return 0;
        };
        let scale = self.scale;
        let top =
            f64::from(self.pad() + self.top()) + f64::from(rect.y) * f64::from(self.glyphs.cell_h);
        let bottom = top + f64::from(rect.rows) * f64::from(self.glyphs.cell_h);
        let y = self.pointer.pos.1 * scale;
        let cell = f64::from(self.glyphs.cell_h);
        if y < top {
            -(((top - y) / cell).floor() as i32 + 1)
        } else if y >= bottom {
            ((y - bottom) / cell).floor() as i32 + 1
        } else {
            0
        }
    }

    /// Starts scrolling if a drag went past the pane's top or bottom.
    fn autoscroll(&mut self, platform: &mut impl Platform) {
        let Some(drag) = self.pointer.drag else {
            return;
        };
        let alt = self
            .screens
            .get(&drag.pane)
            .is_some_and(|s| s.modes & MODE_ALT_SCREEN != 0);
        if self.pointer.autoscroll || alt || self.rows_outside() == 0 {
            return;
        }
        self.pointer.autoscroll = true;
        if !platform.schedule_timer(TimerKind::Autoscroll, Duration::ZERO) {
            self.pointer.autoscroll = false;
        }
    }

    /// One wheel step towards the pointer; faster the farther out it is.
    pub fn autoscroll_tick(&mut self, mods: Mods) -> Option<Duration> {
        let rows = self.rows_outside();
        let cell = self.cell_at(self.pointer.pos);
        let (Some(cell), true) = (cell, rows != 0 && self.pointer.drag.is_some()) else {
            self.pointer.autoscroll = false;
            return None;
        };
        let button = if rows < 0 {
            MouseButton::WheelUp
        } else {
            MouseButton::WheelDown
        };
        self.send_mouse(cell, Some(button), MouseAction::Press, 1, mods);
        let ms = 100u64
            .saturating_sub(20 * u64::from(rows.unsigned_abs()))
            .max(15);
        Some(Duration::from_millis(ms))
    }

    fn send_mouse(
        &mut self,
        cell: Cell,
        button: Option<MouseButton>,
        action: MouseAction,
        clicks: u8,
        mods: Mods,
    ) {
        self.send(ClientMsg::Mouse(MouseInput {
            local: action == MouseAction::Press
                && self.pointer.drag.is_some_and(|d| d.pane == cell.pane)
                && button == Some(MouseButton::Left),
            pane: cell.pane,
            col: cell.col,
            row: cell.row,
            right_half: cell.right_half,
            button,
            action,
            clicks,
            mods,
        }));
    }

    /// Shows the link under the pointer, if any: underlined, with a hand
    /// for a pointer. None while a button is held. The cell comes from the
    /// pointer's position each time, so text or a grid that moved under a
    /// still pointer counts.
    pub fn update_hover(&mut self, platform: &mut impl Platform) {
        let hover = (self.pointer.inside && self.pointer.held.is_none())
            .then(|| self.cell_at(self.pointer.pos))
            .flatten()
            .and_then(|cell| {
                let screen = self.screens.get(&cell.pane)?;
                Some((cell.pane, links::at(screen, cell.col, cell.row)?))
            });
        if hover == self.pointer.hover {
            return;
        }
        let shape = if hover.is_some() {
            PointerShape::Pointer
        } else {
            PointerShape::Text
        };
        platform.set_pointer_shape(shape);
        self.pointer.hover = hover;
        self.request_redraw(platform);
    }

    pub fn on_pointer_enter(&mut self, pos: (f64, f64), mods: Mods, platform: &mut impl Platform) {
        self.pointer.pos = pos;
        self.pointer.inside = true;
        self.pointer.hover = None;
        platform.set_pointer_shape(PointerShape::Text);
        self.on_pointer_move(pos, mods, platform);
    }

    pub fn on_pointer_leave(&mut self, mods: Mods, platform: &mut impl Platform) {
        self.pointer_cancel(mods);
        self.pointer.last = None;
        self.pointer.inside = false;
        self.update_hover(platform);
    }

    pub fn on_pointer_move(&mut self, pos: (f64, f64), mods: Mods, platform: &mut impl Platform) {
        self.pointer.pos = pos;
        let Some(cell) = self.cell_at(self.pointer.pos) else {
            // Over the padding or a gap: no link.
            return self.update_hover(platform);
        };
        self.autoscroll(platform);
        if self.pointer.last == Some(cell) {
            return;
        }
        self.pointer.last = Some(cell);
        self.update_hover(platform);
        if self.pointer.drag.is_some() {
            return self.follow_drag(platform);
        }
        let held = self.pointer.held.map(|(b, _)| b);
        self.send_mouse(cell, held, MouseAction::Motion, 0, mods);
    }

    pub fn on_pointer_press(
        &mut self,
        pos: (f64, f64),
        time: u32,
        button: MouseButton,
        mods: Mods,
        platform: &mut impl Platform,
    ) {
        self.pointer.pos = pos;
        if self.on_banner(pos) {
            self.dismiss_banner(platform);
            return;
        }
        let Some(cell) = self.cell_at(pos) else {
            return;
        };
        // Cmd+click (macOS) or Ctrl+click (Linux) opens the link, and the
        // program does not see it.
        self.update_hover(platform);
        let open_mod = if cfg!(target_os = "macos") {
            mods.logo
        } else {
            mods.ctrl
        };
        if button == MouseButton::Left
            && open_mod
            && let Some((_, link)) = &self.pointer.hover
        {
            if let Err(e) = links::open(&link.target) {
                self.notify(e, platform);
            }
            return;
        }
        let clicks = match self.pointer.last_click {
            Some((t, c, n))
                if button == MouseButton::Left
                    && c.pane == cell.pane
                    && (c.col, c.row) == (cell.col, cell.row)
                    && time.wrapping_sub(t) < MULTI_CLICK_MS =>
            {
                n % 3 + 1
            }
            _ => 1,
        };
        self.pointer.last_click = Some((time, cell, clicks));
        self.pointer.held = Some((button, cell.pane));
        self.pointer.last = Some(cell);
        self.update_hover(platform);
        if button == MouseButton::Left
            && self.selects(cell.pane, mods)
            && let Some(anchor) = self.text_end(cell)
        {
            // As the daemon does for a press it selects with.
            let kind = match clicks {
                2 => Kind::Word,
                3 => Kind::Line,
                _ if mods.ctrl => Kind::Block,
                _ => Kind::Simple,
            };
            self.pointer.drag = Some(Drag {
                pane: cell.pane,
                kind,
                anchor,
                end: anchor,
            });
        }
        self.send_mouse(cell, Some(button), MouseAction::Press, clicks, mods);
        self.show_drag(platform);
    }

    pub fn on_pointer_release(
        &mut self,
        pos: (f64, f64),
        button: MouseButton,
        mods: Mods,
        platform: &mut impl Platform,
    ) {
        self.pointer.pos = pos;
        if self.pointer.held.is_some_and(|(b, _)| b == button) {
            self.end_drag();
            if let Some(cell) = self.cell_at(self.pointer.pos).or(self.pointer.last) {
                self.send_mouse(cell, Some(button), MouseAction::Release, 0, mods);
            }
            self.pointer.held = None;
            self.update_hover(platform);
        }
    }

    /// Releases a held button at the last cell sent: once the pointer has
    /// left or is gone, the compositor sends no release.
    pub fn pointer_cancel(&mut self, mods: Mods) {
        self.end_drag();
        if let Some((button, _)) = self.pointer.held.take()
            && let Some(cell) = self.pointer.last
        {
            self.send_mouse(cell, Some(button), MouseAction::Release, 0, mods);
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn reset_pointer(&mut self, mods: Mods) {
        self.pointer_cancel(mods);
        self.pointer = Pointer::default();
    }

    pub fn on_pointer_scroll(&mut self, pos: (f64, f64), delta: ScrollDelta, mods: Mods) {
        self.pointer.pos = pos;
        let steps = match delta {
            ScrollDelta::Lines(lines) => {
                if lines.fract() == 0.0 {
                    lines
                } else {
                    self.pointer.scroll += lines;
                    let whole = self.pointer.scroll.trunc();
                    self.pointer.scroll -= whole;
                    whole
                }
            }
            ScrollDelta::Pixels(pixels) => {
                self.pointer.scroll += pixels * self.scale / f64::from(self.glyphs.cell_h);
                let whole = self.pointer.scroll.trunc();
                self.pointer.scroll -= whole;
                whole
            }
        };
        let Some(cell) = self.cell_at(self.pointer.pos) else {
            return;
        };
        let button = if steps < 0.0 {
            MouseButton::WheelUp
        } else {
            MouseButton::WheelDown
        };
        for _ in 0..steps.abs() as u32 {
            self.send_mouse(cell, Some(button), MouseAction::Press, 1, mods);
        }
    }
}
