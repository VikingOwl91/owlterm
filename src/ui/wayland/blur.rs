//! Blur behind the window (ext-background-effect-v1), on compositors that
//! offer it. Only asked for while the background is translucent: behind
//! an opaque window there is nothing to see.

use smithay_client_toolkit::compositor::{CompositorState, Region};
use smithay_client_toolkit::reexports::client::globals::GlobalList;
use smithay_client_toolkit::reexports::client::protocol::wl_surface::WlSurface;
use smithay_client_toolkit::reexports::client::{QueueHandle, delegate_noop};
use smithay_client_toolkit::reexports::protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1,
    ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
};

use super::WaylandApp;

pub struct Blur {
    /// None without the protocol: then nothing is blurred.
    effect: Option<ExtBackgroundEffectSurfaceV1>,
    /// The size the blur region was last set for; None if unset.
    region: Option<(u32, u32)>,
}

impl Blur {
    pub fn new(globals: &GlobalList, qh: &QueueHandle<WaylandApp>, surface: &WlSurface) -> Blur {
        let manager: Option<ExtBackgroundEffectManagerV1> = globals.bind(qh, 1..=1, ()).ok();
        Blur {
            effect: manager.map(|m| m.get_background_effect(surface, qh, ())),
            region: None,
        }
    }

    /// Blurs behind a window of `size` (logical pixels), or nothing; the
    /// next commit applies it.
    pub fn update(&mut self, compositor: &CompositorState, size: Option<(u32, u32)>) {
        let Some(effect) = &self.effect else {
            return;
        };
        if size == self.region {
            return;
        }
        match size.map(|size| (size, Region::new(compositor))) {
            Some(((w, h), Ok(region))) => {
                region.add(0, 0, w as i32, h as i32);
                effect.set_blur_region(Some(region.wl_region()));
            }
            Some((_, Err(_))) | None => effect.set_blur_region(None),
        }
        self.region = size;
    }
}

// The manager says what the compositor can do; whatever it is, asking does
// no harm. The effect object has no events.
delegate_noop!(WaylandApp: ignore ExtBackgroundEffectManagerV1);
delegate_noop!(WaylandApp: ignore ExtBackgroundEffectSurfaceV1);
