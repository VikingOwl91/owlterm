//! Pointer input: turns positions into pane cells and sends presses,
//! releases, motion and wheel steps to the daemon, which reports them to
//! the program or uses them itself.

use smithay_client_toolkit::reexports::client::protocol::wl_pointer::WlPointer;
use smithay_client_toolkit::reexports::client::{Connection, QueueHandle};
use smithay_client_toolkit::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
use smithay_client_toolkit::seat::pointer::{AxisScroll, PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::shell::WaylandSurface;

use super::{App, keyboard};
use crate::proto::{ClientMsg, MouseAction, MouseButton, MouseInput, PaneId};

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

    fn send_mouse(
        &mut self,
        cell: Cell,
        button: Option<MouseButton>,
        action: MouseAction,
        clicks: u8,
    ) {
        self.send(ClientMsg::Mouse(MouseInput {
            local: false,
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

    fn pointer_moved(&mut self) {
        let Some(cell) = self.cell_at(self.pointer.pos) else {
            return;
        };
        if self.pointer.last == Some(cell) {
            return;
        }
        self.pointer.last = Some(cell);
        let held = self.pointer.held.map(|(b, _)| b);
        self.send_mouse(cell, held, MouseAction::Motion, 0);
    }

    fn pointer_pressed(&mut self, time: u32, button: MouseButton) {
        let Some(cell) = self.cell_at(self.pointer.pos) else {
            return;
        };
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
        self.send_mouse(cell, Some(button), MouseAction::Press, clicks);
    }

    fn pointer_released(&mut self, button: MouseButton) {
        if self.pointer.held.is_some_and(|(b, _)| b == button) {
            if let Some(cell) = self.cell_at(self.pointer.pos).or(self.pointer.last) {
                self.send_mouse(cell, Some(button), MouseAction::Release, 0);
            }
            self.pointer.held = None;
        }
    }

    /// Releases a held button at the last cell sent: once the pointer has
    /// left or is gone, the compositor sends no release.
    pub fn pointer_cancel(&mut self) {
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
