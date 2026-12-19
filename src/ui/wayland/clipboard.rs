//! Wayland clipboard: reading the selection for Ctrl+Shift+V, offering
//! text programs copy with OSC 52.

use std::io::Read;

use smithay_client_toolkit::data_device_manager::WritePipe;
use smithay_client_toolkit::data_device_manager::data_device::DataDeviceHandler;
use smithay_client_toolkit::data_device_manager::data_offer::{DataOfferHandler, DragOffer};
use smithay_client_toolkit::data_device_manager::data_source::DataSourceHandler;
use smithay_client_toolkit::reexports::calloop::PostAction;
use smithay_client_toolkit::reexports::calloop::generic::NoIoDrop;
use smithay_client_toolkit::reexports::client::protocol::wl_data_device::WlDataDevice;
use smithay_client_toolkit::reexports::client::protocol::wl_data_device_manager::DndAction;
use smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource;
use smithay_client_toolkit::reexports::client::protocol::wl_surface::WlSurface;
use smithay_client_toolkit::reexports::client::{Connection, QueueHandle};

use super::{WaylandApp, WaylandPlatform};

/// Text types in order of preference.
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

/// Pastes larger than this are dropped: a frame holds at most 16 MiB.
const MAX_PASTE: usize = 8 << 20;

impl WaylandPlatform {
    /// Offers `text` as the clipboard. Compositors only accept this from
    /// the focused window, with the serial of a recent input event.
    pub(super) fn copy_text(&mut self, text: String) {
        let (Some(manager), Some(device)) = (&self.data_manager, &self.data_device) else {
            return;
        };
        let source = manager.create_copy_paste_source(&self.qh, TEXT_MIMES);
        source.set_selection(device, self.serial);
        self.offered = Some((source, text));
    }

    /// Reads the clipboard and sends it to the focused pane. The read runs
    /// on the event loop, so pasting our own selection cannot deadlock.
    pub(super) fn request_paste(&mut self) {
        let Some(offer) = self
            .data_device
            .as_ref()
            .and_then(|d| d.data().selection_offer())
        else {
            return;
        };
        let mime = offer.with_mime_types(|offered| {
            TEXT_MIMES
                .into_iter()
                .find(|m| offered.iter().any(|o| o == m))
        });
        let Some(mime) = mime else { return };
        let pipe = match offer.receive(mime.to_owned()) {
            Ok(pipe) => pipe,
            Err(e) => return eprintln!("owlterm: reading the clipboard: {e}"),
        };
        let mut text = Vec::new();
        let read = move |_, file: &mut NoIoDrop<std::fs::File>, app: &mut WaylandApp| {
            // SAFETY: the file is only read from, never replaced or dropped,
            // which is what NoIoDrop guards against.
            read_chunk(unsafe { file.get_mut() }, &mut text, app)
        };
        if let Err(e) = self.loop_handle.insert_source(pipe, read) {
            eprintln!("owlterm: reading the clipboard: {e}");
        }
    }
}

fn read_chunk(file: &mut impl Read, text: &mut Vec<u8>, app: &mut WaylandApp) -> PostAction {
    let mut buf = [0u8; 64 * 1024];
    match file.read(&mut buf) {
        Ok(0) => {
            if text.len() > MAX_PASTE {
                eprintln!("owlterm: clipboard larger than {MAX_PASTE} bytes, not pasted");
            } else {
                let text = String::from_utf8_lossy(text).into_owned();
                app.core.on_paste(text);
            }
            PostAction::Remove
        }
        Ok(n) => {
            text.extend_from_slice(&buf[..n]);
            PostAction::Continue
        }
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => PostAction::Continue,
        Err(e) => {
            eprintln!("owlterm: reading the clipboard: {e}");
            PostAction::Remove
        }
    }
}

// Drag and drop is not supported; owlterm only uses the selection.

impl DataDeviceHandler for WaylandApp {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataDevice,
        _: f64,
        _: f64,
        _: &WlSurface,
    ) {
    }
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, _: f64, _: f64) {}
    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
}

impl DataOfferHandler for WaylandApp {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
}

impl DataSourceHandler for WaylandApp {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: Option<String>,
    ) {
    }
    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &WlDataSource,
        _: String,
        mut pipe: WritePipe,
    ) {
        let Some((offered, text)) = &self.platform.offered else {
            return;
        };
        if offered.inner() != source {
            return;
        }
        // A thread, so a large copy into a slow reader (or owlterm's own
        // paste, which reads on this event loop) cannot block the UI.
        let bytes = text.clone().into_bytes();
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = pipe.write_all(&bytes);
        });
    }
    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        // Another client took over the clipboard.
        if self
            .platform
            .offered
            .as_ref()
            .is_some_and(|(s, _)| s.inner() == source)
        {
            self.platform.offered = None;
        }
    }
    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}
    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}
    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: DndAction) {}
}
