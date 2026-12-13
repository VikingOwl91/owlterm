//! Gives the output of the tests' compositor a scale, as a screen with
//! small pixels has one: a client of its own that asks for it
//! (wlr-output-management).

use std::os::unix::net::UnixStream;
use std::path::Path;

use smithay_client_toolkit::reexports::client::protocol::wl_registry;
use smithay_client_toolkit::reexports::client::{
    Connection, Dispatch, Proxy, QueueHandle, event_created_child,
};
use smithay_client_toolkit::reexports::protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::{self as configured, ZwlrOutputConfigurationHeadV1},
    zwlr_output_configuration_v1::{self as configuration, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self as head, ZwlrOutputHeadV1 as Head},
    zwlr_output_manager_v1::{self as manager, ZwlrOutputManagerV1 as Manager},
    zwlr_output_mode_v1::{self as mode, ZwlrOutputModeV1 as Mode},
};

/// What the compositor told: its outputs, and how its answer went.
#[derive(Default)]
struct Told {
    manager: Option<Manager>,
    heads: Vec<Head>,
    serial: Option<u32>,
    applied: Option<bool>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Told {
    fn event(
        told: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
            && interface == Manager::interface().name
        {
            told.manager = Some(registry.bind(name, version.min(2), qh, ()));
        }
    }
}

impl Dispatch<Manager, ()> for Told {
    fn event(
        told: &mut Self,
        _: &Manager,
        event: manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            manager::Event::Head { head } => told.heads.push(head),
            manager::Event::Done { serial } => told.serial = Some(serial),
            _ => {}
        }
    }
    event_created_child!(Told, Manager, [manager::EVT_HEAD_OPCODE => (Head, ())]);
}

impl Dispatch<Head, ()> for Told {
    fn event(
        _: &mut Self,
        _: &Head,
        _: head::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
    event_created_child!(Told, Head, [head::EVT_MODE_OPCODE => (Mode, ())]);
}

impl Dispatch<Mode, ()> for Told {
    fn event(
        _: &mut Self,
        _: &Mode,
        _: mode::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, ()> for Told {
    fn event(
        told: &mut Self,
        _: &ZwlrOutputConfigurationV1,
        event: configuration::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        told.applied = Some(matches!(event, configuration::Event::Succeeded));
    }
}

impl Dispatch<ZwlrOutputConfigurationHeadV1, ()> for Told {
    fn event(
        _: &mut Self,
        _: &ZwlrOutputConfigurationHeadV1,
        _: configured::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Gives every output of the compositor that listens at `socket` the
/// scale `scale`.
pub fn scales(socket: &Path, scale: f64) {
    let stream = UnixStream::connect(socket).unwrap();
    let conn = Connection::from_socket(stream).unwrap();
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut told = Told::default();
    while told.serial.is_none() {
        queue.blocking_dispatch(&mut told).unwrap();
    }
    let manager = told.manager.clone().unwrap();
    let asked = manager.create_configuration(told.serial.unwrap(), &qh, ());
    for head in &told.heads {
        asked.enable_head(head, &qh, ()).set_scale(scale);
    }
    asked.apply();
    while told.applied.is_none() {
        queue.blocking_dispatch(&mut told).unwrap();
    }
    assert_eq!(
        told.applied,
        Some(true),
        "the compositor took no scale {scale}"
    );
}
