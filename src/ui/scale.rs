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

use super::App;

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
    pub fn new(globals: &GlobalList, qh: &QueueHandle<App>, surface: &WlSurface) -> Scaling {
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

    /// Buffer pixels for a logical size, rounded half away from zero as the
    /// protocol asks.
    pub fn buffer_size(&self, width: u32, height: u32) -> (u32, u32) {
        let scale = |v: u32| (f64::from(v) * self.factor).round() as u32;
        (scale(width), scale(height))
    }

    /// Tells the compositor how the next buffer maps onto the surface.
    pub fn present(&self, surface: &WlSurface, width: u32, height: u32) {
        match &self.viewport {
            Some(viewport) => viewport.set_destination(width as i32, height as i32),
            None => surface.set_buffer_scale(self.factor as i32),
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for App {
    fn event(
        app: &mut App,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            // In 120ths.
            app.set_scale(f64::from(scale) / 120.0);
        }
    }
}

// No events on these.
delegate_noop!(App: ignore WpViewporter);
delegate_noop!(App: ignore WpViewport);
delegate_noop!(App: ignore WpFractionalScaleManagerV1);
