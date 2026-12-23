//! Wayland backend: owns the `sctk` window, `calloop` event loop, clipboard,
//! cursor shape, HiDPI scaling, blur, and `inotify` config watcher.

mod blur;
mod clipboard;
mod keyboard;
mod pointer;
mod scale;
mod watch;

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::{Context, Result};
use smithay_client_toolkit::compositor::{
    CompositorHandler, CompositorState, FrameCallbackData, Region,
};
use smithay_client_toolkit::data_device_manager::DataDeviceManagerState;
use smithay_client_toolkit::data_device_manager::data_device::DataDevice;
use smithay_client_toolkit::data_device_manager::data_source::CopyPasteSource;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop::generic::Generic;
use smithay_client_toolkit::reexports::calloop::ping;
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::{
    EventLoop, Interest, LoopHandle, Mode, PostAction,
};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::globals::registry_queue_init;
use smithay_client_toolkit::reexports::client::protocol::{
    wl_callback, wl_display, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface,
};
use smithay_client_toolkit::reexports::client::{Connection, Dispatch, QueueHandle};
use smithay_client_toolkit::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape, WpCursorShapeDeviceV1,
};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{
    KeyEvent, KeyboardHandler, Keymap, Keysym, Modifiers, RawModifiers,
};
use smithay_client_toolkit::seat::pointer::cursor_shape::CursorShapeManager;
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use tokio::sync::mpsc;

use super::app::{AppCore, Init, Kept, Platform, TimerKind};
use super::config;
use super::net::{NetEvent, UiSender};
use super::pointer::PointerShape;
use super::render::{self, Canvas};
use crate::proto::KeyAction;

pub fn prepare() -> Result<Connection> {
    Connection::connect_to_env().context("connecting to the Wayland compositor")
}

pub fn make_ui_channel() -> Result<(
    UiSender,
    mpsc::UnboundedReceiver<NetEvent>,
    ping::PingSource,
)> {
    let (ping_tx, ping_rx) = ping::make_ping().context("creating UI wakeup ping")?;
    let (tx, rx) = mpsc::unbounded_channel();
    let sender = UiSender::new(tx, move || ping_tx.ping());
    Ok((sender, rx, ping_rx))
}

pub struct WindowOpts {
    pub app_id: String,
    pub title: String,
    pub maximized: bool,
    pub fullscreen: bool,
}

pub fn run_loop(
    wl: Connection,
    init: Init,
    net_rx: mpsc::UnboundedReceiver<NetEvent>,
    ping_rx: ping::PingSource,
    opts: WindowOpts,
) -> Result<()> {
    let (globals, queue) = registry_queue_init(&wl)?;
    let qh = queue.handle();
    let mut event_loop: EventLoop<WaylandApp> = EventLoop::try_new()?;
    WaylandSource::new(wl.clone(), queue)
        .insert(event_loop.handle())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut net_rx = net_rx;
    event_loop
        .handle()
        .insert_source(ping_rx, move |_, _, app: &mut WaylandApp| {
            while let Ok(event) = net_rx.try_recv() {
                app.core.on_net_event(event, &mut app.platform);
            }
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor missing")?;
    let xdg = XdgShell::bind(&globals, &qh).context("xdg_shell missing")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm missing")?;
    let window = xdg.create_window(
        compositor.create_surface(&qh),
        WindowDecorations::RequestServer,
        &qh,
    );
    window.set_title(&opts.title);
    window.set_app_id(&opts.app_id);
    window.set_min_size(Some((200, 120)));
    if opts.maximized {
        window.set_maximized();
    }
    if opts.fullscreen {
        window.set_fullscreen(None);
    }
    let scaling = scale::Scaling::new(&globals, &qh, window.wl_surface());
    let blur = blur::Blur::new(&globals, &qh, window.wl_surface());
    window.commit();

    let core = AppCore::new(init)?;
    let pool = SlotPool::new(800 * 600 * 4, &shm)?;
    let platform = WaylandPlatform {
        compositor,
        shm,
        pool,
        window,
        data_manager: DataDeviceManagerState::bind(&globals, &qh).ok(),
        data_device: None,
        offered: None,
        serial: 0,
        cursor_shapes: CursorShapeManager::bind(&globals, &qh).ok(),
        cursor_shape_device: None,
        pointer_enter_serial: None,
        opaque: None,
        maximized: false,
        fullscreen: false,
        blur,
        scaling,
        qh: qh.clone(),
        loop_handle: event_loop.handle(),
    };
    let mut app = WaylandApp {
        core,
        platform,
        registry: RegistryState::new(&globals),
        seat: SeatState::new(&globals, &qh),
        outputs: OutputState::new(&globals, &qh),
        keyboard: None,
        released_keyboards: VecDeque::new(),
        confirmed_keyboards: Vec::new(),
        display: wl.display(),
        mods: Modifiers::default(),
        keymap: keyboard::Keymap::default(),
        wl_pointer: None,
        config_watch: None,
    };

    // inotify sees a save as it happens; looking once a second is the
    // fallback where it cannot start.
    match config::dir().map(watch::Watch::new) {
        Some(Ok(watch)) => {
            let fd = watch.fd().context("watching the config")?;
            app.config_watch = Some(watch);
            let source = Generic::new(fd, Interest::READ, Mode::Level);
            event_loop
                .handle()
                .insert_source(source, |_, _, app| {
                    let Some(watch) = &mut app.config_watch else {
                        return Ok(PostAction::Remove);
                    };
                    let (touched, lost) = (watch.read(), watch.lost());
                    if touched {
                        app.core.on_config_touched(&mut app.platform);
                    }
                    if !lost {
                        return Ok(PostAction::Continue);
                    }
                    app.config_watch = None;
                    if let Err(e) = app.platform.start_config_poll(super::app::CONFIG_POLL) {
                        eprintln!("owlterm: {e}: Ctrl+Shift+R reads the config");
                    }
                    Ok(PostAction::Remove)
                })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        Some(Err(e)) => {
            eprintln!("owlterm: cannot watch the config ({e}): looking at it every second");
            app.platform.start_config_poll(super::app::CONFIG_POLL)?;
        }
        // No home: no config.
        None => {}
    }

    while !app.core.exit {
        event_loop.dispatch(Duration::from_millis(100), &mut app)?;
        // The last handle on a released keyboard goes here, outside
        // dispatch: see remove_capability.
        app.confirmed_keyboards.clear();
    }
    Ok(())
}

pub(super) struct WaylandPlatform {
    compositor: CompositorState,
    shm: Shm,
    pool: SlotPool,
    pub(super) window: Window,
    data_manager: Option<DataDeviceManagerState>,
    data_device: Option<DataDevice>,
    pub(super) offered: Option<(CopyPasteSource, String)>,
    pub(super) serial: u32,
    cursor_shapes: Option<CursorShapeManager>,
    cursor_shape_device: Option<WpCursorShapeDeviceV1>,
    pub(super) pointer_enter_serial: Option<u32>,
    opaque: Option<(u32, u32)>,
    /// As the compositor last said.
    maximized: bool,
    fullscreen: bool,
    blur: blur::Blur,
    scaling: scale::Scaling,
    qh: QueueHandle<WaylandApp>,
    loop_handle: LoopHandle<'static, WaylandApp>,
}

impl WaylandPlatform {
    fn update_opaque_region(&mut self, (width, height): (u32, u32), alpha: u8) {
        let wanted = (alpha == 255).then_some((width, height));
        if wanted == self.opaque {
            return;
        }
        let surface = self.window.wl_surface();
        match wanted.map(|size| (size, Region::new(&self.compositor))) {
            Some(((w, h), Ok(region))) => {
                region.add(0, 0, w as i32, h as i32);
                surface.set_opaque_region(Some(region.wl_region()));
            }
            Some((_, Err(_))) | None => surface.set_opaque_region(None),
        }
        self.opaque = wanted;
    }
}

impl Platform for WaylandPlatform {
    fn set_title(&mut self, title: &str) {
        self.window.set_title(title);
    }

    fn set_pointer_shape(&mut self, shape: PointerShape) {
        if let (Some(device), Some(serial)) = (&self.cursor_shape_device, self.pointer_enter_serial)
        {
            device.set_shape(
                serial,
                match shape {
                    PointerShape::Pointer => Shape::Pointer,
                    PointerShape::Text => Shape::Text,
                },
            );
        }
    }

    fn copy(&mut self, text: String) {
        self.copy_text(text);
    }

    fn paste(&mut self) {
        self.request_paste();
    }

    fn kept(&self) -> Kept {
        Kept {
            maximized: self.maximized,
            fullscreen: self.fullscreen,
            clipboard: self.offered.as_ref().map(|(_, text)| text.clone()),
        }
    }

    fn present(
        &mut self,
        canvas: &Canvas,
        damage: &[render::Rect],
        logical_size: (u32, u32),
        alpha: u8,
        blur: bool,
    ) -> bool {
        let (width, height) = (canvas.width, canvas.height);
        let stride = width as i32 * 4;
        let (buffer, dst_buf) = match self.pool.create_buffer(
            width as i32,
            height as i32,
            stride,
            if alpha == 255 {
                wl_shm::Format::Xrgb8888
            } else {
                wl_shm::Format::Argb8888
            },
        ) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("owlterm: shm buffer: {e}");
                return false;
            }
        };
        // A pool buffer may be one that never held the last frame: copy all
        // of it, but tell the compositor only what changed.
        for (dst, src) in dst_buf.as_chunks_mut::<4>().0.iter_mut().zip(&canvas.px) {
            *dst = src.to_le_bytes();
        }
        self.update_opaque_region(logical_size, alpha);
        let blurred = blur.then_some(logical_size);
        self.blur.update(&self.compositor, blurred);
        let surface = self.window.wl_surface();
        self.scaling
            .present(surface, logical_size.0, logical_size.1);
        for r in damage {
            surface.damage_buffer(r.x as i32, r.y as i32, r.w as i32, r.h as i32);
        }
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        if buffer.attach_to(surface).is_err() {
            return false;
        }
        self.window.commit();
        true
    }

    fn schedule_timer(&mut self, kind: TimerKind, after: Duration) -> bool {
        let timer = if after.is_zero() {
            Timer::immediate()
        } else {
            Timer::from_duration(after)
        };
        self.loop_handle
            .insert_source(timer, move |_, _, app: &mut WaylandApp| {
                let mods = keyboard::mods(app.mods);
                app.core.on_timer(kind, mods, &mut app.platform);
                TimeoutAction::Drop
            })
            .is_ok()
    }

    fn start_config_poll(&mut self, interval: Duration) -> Result<()> {
        self.loop_handle
            .insert_source(Timer::from_duration(interval), move |_, _, app| {
                app.core.on_config_poll(&mut app.platform);
                TimeoutAction::ToDuration(interval)
            })
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(())
    }
}

pub(super) struct WaylandApp {
    pub(super) core: AppCore,
    pub(super) platform: WaylandPlatform,
    registry: RegistryState,
    seat: SeatState,
    outputs: OutputState,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    released_keyboards: VecDeque<wl_keyboard::WlKeyboard>,
    confirmed_keyboards: Vec<wl_keyboard::WlKeyboard>,
    display: wl_display::WlDisplay,
    mods: Modifiers,
    keymap: keyboard::Keymap,
    wl_pointer: Option<wl_pointer::WlPointer>,
    config_watch: Option<watch::Watch>,
}

impl WaylandApp {
    fn on_key(&mut self, event: KeyEvent, action: KeyAction) {
        if std::env::var_os("OWLTERM_DEBUG_KEYS").is_some() {
            eprintln!(
                "key {action:?} {:?} utf8={:?} mods={:?}",
                event.keysym, event.utf8, self.mods
            );
        }
        let mods = keyboard::mods(self.mods);
        let shortcut = keyboard::shortcut_key(event.keysym);
        let input = self.keymap.input(&event, self.mods, action);
        self.core.on_key(
            event.raw_code,
            action,
            shortcut,
            mods,
            input,
            &mut self.platform,
        );
    }
}

impl CompositorHandler for WaylandApp {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        factor: i32,
    ) {
        // With fractional scaling its events are the ones to follow.
        if !self.platform.scaling.fractional() {
            self.platform.scaling.factor = f64::from(factor);
            self.core.on_scale(f64::from(factor), &mut self.platform);
        }
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.core.on_frame(&mut self.platform);
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for WaylandApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for WaylandApp {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.core.on_close_requested();
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        // Some compositors call a tiled window maximized too. Nobody asked
        // for that, and asking for it could take the window out of its tile.
        self.platform.maximized = configure.is_maximized() && !configure.is_tiled();
        self.platform.fullscreen = configure.is_fullscreen();
        self.core.on_configure(
            (
                configure.new_size.0.map(|v| v.get()),
                configure.new_size.1.map(|v| v.get()),
            ),
            &mut self.platform,
        );
    }
}

impl SeatHandler for WaylandApp {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard && self.platform.data_device.is_none() {
            self.platform.data_device = self
                .platform
                .data_manager
                .as_ref()
                .map(|m| m.get_data_device(qh, &seat));
        }
        if cap == Capability::Pointer && self.wl_pointer.is_none() {
            match self.seat.get_pointer(qh, &seat) {
                Ok(p) => self.wl_pointer = Some(p),
                Err(e) => eprintln!("owlterm: pointer: {e}"),
            }
        }
        if cap == Capability::Keyboard && self.keyboard.is_none() {
            let repeat = Box::new(|app: &mut WaylandApp, _: &wl_keyboard::WlKeyboard, event| {
                app.on_key(event, KeyAction::Repeat)
            });
            match self.seat.get_keyboard_with_repeat(
                qh,
                &seat,
                None,
                self.platform.loop_handle.clone(),
                repeat,
            ) {
                Ok(kb) => self.keyboard = Some(kb),
                Err(e) => eprintln!("owlterm: keyboard: {e}"),
            }
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard
            && let Some(kb) = self.keyboard.take()
        {
            kb.release();
            self.released_keyboards.push_back(kb);
            self.display.sync(&self.platform.qh, KeyboardReleased);
        }
        if cap == Capability::Pointer
            && let Some(p) = self.wl_pointer.take()
        {
            if let Some(device) = self.platform.cursor_shape_device.take() {
                device.destroy();
            }
            p.release();
            self.core.reset_pointer(keyboard::mods(self.mods));
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for WaylandApp {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        serial: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.platform.serial = serial;
        self.core.on_focus(true, &mut self.platform);
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        self.core.on_focus(false, &mut self.platform);
    }
    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.platform.serial = serial;
        self.on_key(event, KeyAction::Press);
    }
    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.on_key(event, KeyAction::Repeat);
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.platform.serial = serial;
        self.on_key(event, KeyAction::Release);
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        mods: Modifiers,
        _: RawModifiers,
        layout: u32,
    ) {
        self.mods = mods;
        self.keymap.group = layout;
    }
    fn update_keymap(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        keymap: Keymap<'_>,
    ) {
        self.keymap.set_keymap(keymap.as_string());
    }
}

impl ShmHandler for WaylandApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.platform.shm
    }
}

impl ProvidesRegistryState for WaylandApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(WaylandApp);

struct KeyboardReleased;

impl Dispatch<wl_callback::WlCallback, KeyboardReleased> for WaylandApp {
    fn event(
        app: &mut WaylandApp,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &KeyboardReleased,
        _: &Connection,
        _: &QueueHandle<WaylandApp>,
    ) {
        if let Some(kb) = app.released_keyboards.pop_front() {
            app.confirmed_keyboards.push(kb);
        }
    }
}
smithay_client_toolkit::delegate_dispatch2!(WaylandApp);
