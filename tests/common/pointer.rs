//! A pointer for the tests' compositor, which has none without a
//! screen: a client of its own that asks for a virtual one
//! (wlr-virtual-pointer) and moves it. It lives in the test, so the
//! pointer stays where it was put until the test is over.

use std::os::unix::net::UnixStream;
use std::path::Path;

use smithay_client_toolkit::reexports::client::globals::{GlobalListContents, registry_queue_init};
use smithay_client_toolkit::reexports::client::protocol::{
    wl_output, wl_pointer, wl_registry, wl_seat,
};
use smithay_client_toolkit::reexports::client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use smithay_client_toolkit::reexports::protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 as Manager,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1 as Virtual,
};

/// The left button, as Linux numbers it (BTN_LEFT).
pub const LEFT: u32 = 272;

/// What the compositor tells: the size of its output.
#[derive(Default)]
struct Told {
    size: Option<(u32, u32)>,
}

impl Dispatch<wl_output::WlOutput, ()> for Told {
    fn event(
        told: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode { width, height, .. } = event {
            told.size = Some((width as u32, height as u32));
        }
    }
}

/// Nothing these say is of use here.
macro_rules! unheard {
    ($proxy:ty, $data:ty) => {
        impl Dispatch<$proxy, $data> for Told {
            fn event(
                _: &mut Self,
                _: &$proxy,
                _: <$proxy as Proxy>::Event,
                _: &$data,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }
    };
}
unheard!(wl_registry::WlRegistry, GlobalListContents);
unheard!(wl_seat::WlSeat, ());
unheard!(Manager, ());
unheard!(Virtual, ());

pub struct Pointer {
    queue: EventQueue<Told>,
    told: Told,
    pointer: Virtual,
    size: (u32, u32),
    /// The time its events carry, in milliseconds.
    time: u32,
}

impl Pointer {
    /// A pointer on the compositor that listens at `socket`.
    pub fn on(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        let conn = Connection::from_socket(stream).unwrap();
        let (globals, mut queue) = registry_queue_init::<Told>(&conn).unwrap();
        let qh = queue.handle();
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).unwrap();
        let _output: wl_output::WlOutput = globals.bind(&qh, 1..=4, ()).unwrap();
        let manager: Manager = globals
            .bind(&qh, 1..=2, ())
            .expect("the compositor has wlr-virtual-pointer");
        let pointer = manager.create_virtual_pointer(Some(&seat), &qh, ());
        let mut told = Told::default();
        queue.roundtrip(&mut told).unwrap();
        let size = told.size.expect("the output has a size");
        Self {
            queue,
            told,
            pointer,
            size,
            time: 0,
        }
    }

    /// The size of the output in pixels. cage gives a window all of it.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Ends what was sent since the last time, and has the compositor
    /// take it. `later` is how far its clock went meanwhile.
    fn sent(&mut self, later: u32) {
        self.pointer.frame();
        self.time += later;
        self.queue.roundtrip(&mut self.told).unwrap();
    }

    /// Moves to the pixel `(x, y)` of the output.
    pub fn moves(&mut self, (x, y): (u32, u32)) {
        let (width, height) = self.size;
        self.pointer.motion_absolute(self.time, x, y, width, height);
        self.sent(10);
    }

    pub fn presses(&mut self, button: u32) {
        let pressed = wl_pointer::ButtonState::Pressed;
        self.pointer.button(self.time, button, pressed);
        self.sent(10);
    }

    pub fn releases(&mut self, button: u32) {
        let released = wl_pointer::ButtonState::Released;
        self.pointer.button(self.time, button, released);
        self.sent(10);
    }

    /// Lets a second go by on the clock of its events: what comes next
    /// is no further click of the last press.
    fn rests(&mut self) {
        self.time += 1000;
    }

    /// Clicks the left button at a pixel, `times` in a row: two for a
    /// double click, three for a triple one.
    pub fn clicks(&mut self, at: (u32, u32), times: u32) {
        self.rests();
        self.moves(at);
        for _ in 0..times {
            self.presses(LEFT);
            self.releases(LEFT);
        }
    }

    /// Holds the left button from one pixel to another, by way of the
    /// middle between them.
    pub fn drags(&mut self, from: (u32, u32), to: (u32, u32)) {
        self.rests();
        self.moves(from);
        self.presses(LEFT);
        self.moves(((from.0 + to.0) / 2, (from.1 + to.1) / 2));
        self.moves(to);
        self.releases(LEFT);
    }

    /// Turns the wheel by `clicks`: up, into the history, when negative.
    pub fn wheel(&mut self, clicks: i32) {
        let vertical = wl_pointer::Axis::VerticalScroll;
        self.pointer.axis_source(wl_pointer::AxisSource::Wheel);
        self.pointer
            .axis_discrete(self.time, vertical, 15.0 * f64::from(clicks), clicks);
        self.sent(10);
    }
}
