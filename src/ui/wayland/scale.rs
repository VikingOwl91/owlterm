//! HiDPI: the buffer is drawn at the output's scale, fractional ones
//! included (wp_fractional_scale_v1 with wp_viewporter), so text stays
//! sharp instead of being stretched by the compositor.

use smithay_client_toolkit::reexports::client::globals::GlobalList;
use smithay_client_toolkit::reexports::client::protocol::wl_surface::WlSurface;
use smithay_client_toolkit::reexports::client::{Connection, Dispatch, QueueHandle, delegate_noop};
use smithay_client_toolkit::reexports::protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use super::WaylandApp;

pub struct Scaling {
    /// Maps the buffer onto the window's logical size; None without
    /// wp_viewporter, where only whole scales work (wl_surface buffer scale).
    viewport: Option<WpViewport>,
    /// Kept alive for its preferred_scale events; None without the
    /// protocol, where the integer scale from sctk applies.
    fractional: Option<WpFractionalScaleV1>,
    pub factor: f64,
}

impl Scaling {
    pub fn new(globals: &GlobalList, qh: &QueueHandle<WaylandApp>, surface: &WlSurface) -> Scaling {
        let viewporter: Option<WpViewporter> = globals.bind(qh, 1..=1, ()).ok();
        let viewport = viewporter.map(|v| v.get_viewport(surface, qh, ()));
        // Fractional scales need the viewport to present the buffer.
        let fractional = viewport.as_ref().and_then(|_| {
            let manager: WpFractionalScaleManagerV1 = globals.bind(qh, 1..=1, ()).ok()?;
            Some(manager.get_fractional_scale(surface, qh, ()))
        });
        Scaling {
            viewport,
            fractional,
            factor: 1.0,
        }
    }

    pub fn fractional(&self) -> bool {
        self.fractional.is_some()
    }

    /// Tells the compositor how the next buffer maps onto the surface.
    pub fn present(&self, surface: &WlSurface, width: u32, height: u32) {
        match &self.viewport {
            Some(viewport) => viewport.set_destination(width as i32, height as i32),
            None => surface.set_buffer_scale(self.factor as i32),
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for WaylandApp {
    fn event(
        app: &mut WaylandApp,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<WaylandApp>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            // In 120ths.
            app.platform.scaling.factor = f64::from(scale) / 120.0;
            app.core
                .on_scale(f64::from(scale) / 120.0, &mut app.platform);
        }
    }
}

// No events on these.
delegate_noop!(WaylandApp: ignore WpViewporter);
delegate_noop!(WaylandApp: ignore WpViewport);
delegate_noop!(WaylandApp: ignore WpFractionalScaleManagerV1);
