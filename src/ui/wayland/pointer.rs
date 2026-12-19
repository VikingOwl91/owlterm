//! Wayland pointer event translation into platform-independent `AppCore`
//! pointer calls.

use smithay_client_toolkit::reexports::client::protocol::wl_pointer::WlPointer;
use smithay_client_toolkit::reexports::client::{Connection, QueueHandle};
use smithay_client_toolkit::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
use smithay_client_toolkit::seat::pointer::{AxisScroll, PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::shell::WaylandSurface;

use super::{WaylandApp, keyboard};
use crate::proto::MouseButton;
use crate::ui::pointer::ScrollDelta;

// linux/input-event-codes.h
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

impl PointerHandler for WaylandApp {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        pointer: &WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if &event.surface != self.platform.window.wl_surface() {
                continue;
            }
            let mods = keyboard::mods(self.mods);
            match event.kind {
                PointerEventKind::Enter { serial } => {
                    self.platform.pointer_enter_serial = Some(serial);
                    if let Some(manager) = &self.platform.cursor_shapes {
                        let device = self
                            .platform
                            .cursor_shape_device
                            .get_or_insert_with(|| manager.get_shape_device(pointer, qh));
                        device.set_shape(serial, Shape::Text);
                    }
                    self.core
                        .on_pointer_enter(event.position, mods, &mut self.platform);
                }
                PointerEventKind::Leave { .. } => {
                    self.core.on_pointer_leave(mods, &mut self.platform);
                }
                PointerEventKind::Motion { .. } => {
                    self.core
                        .on_pointer_move(event.position, mods, &mut self.platform);
                }
                PointerEventKind::Press {
                    time,
                    button,
                    serial,
                } => {
                    self.platform.serial = serial;
                    if let Some(button) = mouse_button(button) {
                        self.core.on_pointer_press(
                            event.position,
                            time,
                            button,
                            mods,
                            &mut self.platform,
                        );
                    } else if self.core.on_banner(event.position) {
                        self.core.dismiss_banner(&mut self.platform);
                    }
                }
                PointerEventKind::Release { button, .. } => {
                    if let Some(button) = mouse_button(button) {
                        self.core.on_pointer_release(
                            event.position,
                            button,
                            mods,
                            &mut self.platform,
                        );
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let delta = scroll_delta(vertical);
                    self.core.on_pointer_scroll(event.position, delta, mods);
                }
            }
        }
    }
}

fn scroll_delta(vertical: AxisScroll) -> ScrollDelta {
    // Wheels give steps (in 120ths on newer compositors), touchpads pixels.
    if vertical.discrete != 0 && vertical.value120 == 0 {
        ScrollDelta::Lines(f64::from(vertical.discrete))
    } else if vertical.value120 != 0 {
        ScrollDelta::Lines(f64::from(vertical.value120) / 120.0)
    } else {
        ScrollDelta::Pixels(vertical.absolute)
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
