//! Pointer input: turns positions into pane cells and sends presses,
//! releases, motion and wheel steps to the daemon, which reports them to
//! the program or uses them itself. A selecting drag the window follows
//! itself: it shows the selection as it goes and tells the daemon where
//! it ended, so a remote daemon sees no message per cell.

use std::time::Duration;

use smithay_client_toolkit::reexports::client::protocol::wl_pointer::WlPointer;
use smithay_client_toolkit::reexports::client::{Connection, QueueHandle};
use smithay_client_toolkit::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
use smithay_client_toolkit::seat::pointer::{AxisScroll, PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::shell::WaylandSurface;

use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};

use super::{App, keyboard};
use crate::links::{self, Cells, Link};
use crate::proto::{
    ClientMsg, GridPoint, MODE_ALT_SCREEN, MODE_MOUSE, MODE_VI, MouseAction, MouseButton,
    MouseInput, PaneId,
};
use crate::select::{self, End, Kind};

// linux/input-event-codes.h
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// Presses closer together than this on one cell count as a double or
/// triple click.
const MULTI_CLICK_MS: u32 = 400;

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
    /// From the last enter, to set the pointer's shape with.
    enter_serial: Option<u32>,
    /// The pointer is over the window.
    inside: bool,
}

impl Pointer {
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

impl App {
    /// The cell at the pointer. While a button is held the cell is in the
    /// pane it was pressed in, clamped to that pane's edges.
    fn cell_at(&self, (x, y): (f64, f64)) -> Option<Cell> {
        let layout = self.layout.as_ref()?;
        let (cw, ch) = (f64::from(self.glyphs.cell_w), f64::from(self.glyphs.cell_h));
        // Surface coordinates are logical pixels, cells buffer pixels.
        let scale = self.scaling.factor;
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
    fn selects(&self, pane: PaneId) -> bool {
        self.screens.get(&pane).is_some_and(|s| {
            (s.modes & MODE_MOUSE == 0 || self.mods.shift) && s.modes & MODE_VI == 0
        })
    }

    /// Shows the drag's selection; the pane's screen carries it until the
    /// daemon's next one.
    fn show_drag(&mut self) {
        let Some(drag) = self.pointer.drag else {
            return;
        };
        if let Some(screen) = self.screens.get_mut(&drag.pane) {
            screen.selection = select::range(screen, drag.kind, drag.anchor, drag.end);
            self.request_redraw();
        }
    }

    /// Moves the drag's end to the pointer, as after the text scrolled.
    pub fn follow_drag(&mut self) {
        if let Some(cell) = self.cell_at(self.pointer.pos)
            && let Some(end) = self.text_end(cell)
            && let Some(drag) = &mut self.pointer.drag
        {
            drag.end = end;
        }
        self.show_drag();
    }

    /// Tells the daemon where the drag's end is, before a copy.
    pub fn sync_drag(&self) {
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
        let scale = self.scaling.factor;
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
    fn autoscroll(&mut self) {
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
        let timer = Timer::immediate();
        let inserted = self
            .loop_handle
            .insert_source(timer, |_, _, app| app.autoscroll_tick());
        if inserted.is_err() {
            self.pointer.autoscroll = false;
        }
    }

    /// One wheel step towards the pointer; faster the farther out it is.
    fn autoscroll_tick(&mut self) -> TimeoutAction {
        let rows = self.rows_outside();
        let cell = self.cell_at(self.pointer.pos);
        let (Some(cell), true) = (cell, rows != 0 && self.pointer.drag.is_some()) else {
            self.pointer.autoscroll = false;
            return TimeoutAction::Drop;
        };
        let button = if rows < 0 {
            MouseButton::WheelUp
        } else {
            MouseButton::WheelDown
        };
        self.send_mouse(cell, Some(button), MouseAction::Press, 1);
        let ms = 100u64
            .saturating_sub(20 * u64::from(rows.unsigned_abs()))
            .max(15);
        TimeoutAction::ToDuration(Duration::from_millis(ms))
    }

    fn send_mouse(
        &mut self,
        cell: Cell,
        button: Option<MouseButton>,
        action: MouseAction,
        clicks: u8,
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
            mods: keyboard::mods(self.mods),
        }));
    }

    /// Shows the link under the pointer, if any: underlined, with a hand
    /// for a pointer. None while a button is held. The cell comes from the
    /// pointer's position each time, so text or a grid that moved under a
    /// still pointer counts.
    pub fn update_hover(&mut self) {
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
        if let (Some(device), Some(serial)) = (&self.cursor_shape_device, self.pointer.enter_serial)
        {
            device.set_shape(
                serial,
                if hover.is_some() {
                    Shape::Pointer
                } else {
                    Shape::Text
                },
            );
        }
        self.pointer.hover = hover;
        self.request_redraw();
    }

    fn pointer_moved(&mut self) {
        let Some(cell) = self.cell_at(self.pointer.pos) else {
            // Over the padding or a gap: no link.
            return self.update_hover();
        };
        self.autoscroll();
        if self.pointer.last == Some(cell) {
            return;
        }
        self.pointer.last = Some(cell);
        self.update_hover();
        if self.pointer.drag.is_some() {
            return self.follow_drag();
        }
        let held = self.pointer.held.map(|(b, _)| b);
        self.send_mouse(cell, held, MouseAction::Motion, 0);
    }

    fn pointer_pressed(&mut self, time: u32, button: MouseButton) {
        let Some(cell) = self.cell_at(self.pointer.pos) else {
            return;
        };
        // Ctrl+click opens the link, and the program does not see it.
        self.update_hover();
        if button == MouseButton::Left
            && self.mods.ctrl
            && let Some((_, link)) = &self.pointer.hover
        {
            if let Err(e) = links::open(&link.target) {
                self.notify(e);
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
        self.update_hover();
        if button == MouseButton::Left
            && self.selects(cell.pane)
            && let Some(anchor) = self.text_end(cell)
        {
            // As the daemon does for a press it selects with.
            let kind = match clicks {
                2 => Kind::Word,
                3 => Kind::Line,
                _ if self.mods.ctrl => Kind::Block,
                _ => Kind::Simple,
            };
            self.pointer.drag = Some(Drag {
                pane: cell.pane,
                kind,
                anchor,
                end: anchor,
            });
        }
        self.send_mouse(cell, Some(button), MouseAction::Press, clicks);
        self.show_drag();
    }

    fn pointer_released(&mut self, button: MouseButton) {
        if self.pointer.held.is_some_and(|(b, _)| b == button) {
            self.end_drag();
            if let Some(cell) = self.cell_at(self.pointer.pos).or(self.pointer.last) {
                self.send_mouse(cell, Some(button), MouseAction::Release, 0);
            }
            self.pointer.held = None;
            self.update_hover();
        }
    }

    /// Releases a held button at the last cell sent: once the pointer has
    /// left or is gone, the compositor sends no release.
    pub fn pointer_cancel(&mut self) {
        self.end_drag();
        if let Some((button, _)) = self.pointer.held.take()
            && let Some(cell) = self.pointer.last
        {
            self.send_mouse(cell, Some(button), MouseAction::Release, 0);
        }
    }

    fn pointer_scrolled(&mut self, vertical: AxisScroll) {
        // Wheels give steps (in 120ths on newer compositors), touchpads
        // pixels: those count a line per cell height.
        let steps = if vertical.discrete != 0 && vertical.value120 == 0 {
            f64::from(vertical.discrete)
        } else {
            self.pointer.scroll += if vertical.value120 != 0 {
                f64::from(vertical.value120) / 120.0
            } else {
                vertical.absolute * self.scaling.factor / f64::from(self.glyphs.cell_h)
            };
            let whole = self.pointer.scroll.trunc();
            self.pointer.scroll -= whole;
            whole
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
            self.send_mouse(cell, Some(button), MouseAction::Press, 1);
        }
    }
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        pointer: &WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if &event.surface != self.window.wl_surface() {
                continue;
            }
            self.pointer.pos = event.position;
            match event.kind {
                PointerEventKind::Enter { serial } => {
                    self.pointer.enter_serial = Some(serial);
                    self.pointer.inside = true;
                    // The shape is set again below if there is a link.
                    self.pointer.hover = None;
                    if let Some(manager) = &self.cursor_shapes {
                        let device = self
                            .cursor_shape_device
                            .get_or_insert_with(|| manager.get_shape_device(pointer, qh));
                        device.set_shape(serial, Shape::Text);
                    }
                    self.pointer_moved();
                }
                PointerEventKind::Leave { .. } => {
                    self.pointer_cancel();
                    self.pointer.last = None;
                    self.pointer.inside = false;
                    self.update_hover();
                }
                PointerEventKind::Motion { .. } => self.pointer_moved(),
                PointerEventKind::Press {
                    time,
                    button,
                    serial,
                } => {
                    self.serial = serial;
                    if self.on_banner(event.position) {
                        self.dismiss_banner();
                    } else if let Some(button) = mouse_button(button) {
                        self.pointer_pressed(time, button);
                    }
                }
                PointerEventKind::Release { button, .. } => {
                    if let Some(button) = mouse_button(button) {
                        self.pointer_released(button);
                    }
                }
                PointerEventKind::Axis { vertical, .. } => self.pointer_scrolled(vertical),
            }
        }
    }
}

fn mouse_button(code: u32) -> Option<MouseButton> {
    match code {
        BTN_LEFT => Some(MouseButton::Left),
        BTN_MIDDLE => Some(MouseButton::Middle),
        BTN_RIGHT => Some(MouseButton::Right),
        _ => None,
    }
}
