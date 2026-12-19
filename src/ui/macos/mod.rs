//! Native macOS backend using AppKit (`objc2-app-kit`), CoreGraphics
//! (`CGImage` on `CALayer`), `NSVisualEffectView`, `NSPasteboard`, `NSMenu`,
//! and `NSTextInputClient`.

mod keyboard;

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Context, Result};
use dispatch2::DispatchQueue;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSAutoresizingMaskOptions, NSBackingStoreType,
    NSColor, NSCursor, NSEvent, NSEventModifierFlags, NSMenu, NSMenuItem, NSPasteboard,
    NSPasteboardTypeString, NSTextInputClient, NSTrackingArea, NSTrackingAreaOptions, NSView,
    NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
    NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_core_foundation::{CFData, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapInfo, CGColorSpace, CGDataProvider, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRange,
    NSRect, NSSize, NSString,
};
use objc2_quartz_core::CALayer;
use tokio::sync::mpsc;

use super::app::{AppCore, CONFIG_POLL, Init, Platform, TimerKind};
use super::net::{NetEvent, UiSender};
use super::pointer::{PointerShape, ScrollDelta};
use super::render::{self, Canvas};
use crate::proto::{ClientMsg, Key, KeyAction, KeyInput, Mods, MouseButton};

/// Maximum paste size matching the Wayland backend (8 MiB).
const MAX_PASTE: usize = 8 << 20;

pub fn prepare() -> Result<MainThreadMarker> {
    MainThreadMarker::new().context("macOS UI must run on the main thread")
}

pub fn make_ui_channel() -> Result<(UiSender, mpsc::UnboundedReceiver<NetEvent>)> {
    let (tx, rx) = mpsc::unbounded_channel();
    let sender = UiSender::new(tx, move || {
        DispatchQueue::main().exec_async(|| {
            drain_pending_net_events();
        });
    });
    Ok((sender, rx))
}

thread_local! {
    static ACTIVE_STATE: RefCell<Option<Rc<RefCell<AppState>>>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut AppState) -> R) -> Option<R> {
    ACTIVE_STATE.with(|slot| {
        let state = slot.borrow().clone()?;
        let mut guard = state.borrow_mut();
        Some(f(&mut guard))
    })
}

fn drain_pending_net_events() {
    let _ = with_state(|state| {
        while let Ok(event) = state.net_rx.try_recv() {
            state.core.on_net_event(event, &mut state.platform);
        }
        if state.core.exit {
            state.terminate();
        }
    });
}

struct AppState {
    core: AppCore,
    platform: MacosPlatform,
    net_rx: mpsc::UnboundedReceiver<NetEvent>,
    mods: Mods,
    raw_flags: usize,
    marked_text: String,
    text_inserted: bool,
    terminated: bool,
}

impl AppState {
    fn terminate(&mut self) {
        if self.terminated {
            return;
        }
        self.terminated = true;
        let app = NSApplication::sharedApplication(self.platform.mtm);
        app.stop(None);
    }
}

struct MacosPlatform {
    mtm: MainThreadMarker,
    window: Retained<NSWindow>,
    view: Retained<OwltermView>,
    effect_view: Retained<NSVisualEffectView>,
    net: mpsc::UnboundedSender<ClientMsg>,
    config_poll_started: Cell<bool>,
}

impl Platform for MacosPlatform {
    fn set_title(&mut self, title: &str) {
        self.window.setTitle(&NSString::from_str(title));
    }

    fn set_pointer_shape(&mut self, shape: PointerShape) {
        let cursor = match shape {
            PointerShape::Text => NSCursor::IBeamCursor(),
            PointerShape::Pointer => NSCursor::pointingHandCursor(),
        };
        cursor.set();
    }

    fn copy(&mut self, text: String) {
        let pb = NSPasteboard::generalPasteboard();
        pb.clearContents();
        let ns = NSString::from_str(&text);
        unsafe {
            pb.setString_forType(&ns, NSPasteboardTypeString);
        }
    }

    fn paste(&mut self) {
        let pb = NSPasteboard::generalPasteboard();
        let Some(ns) = (unsafe { pb.stringForType(NSPasteboardTypeString) }) else {
            return;
        };
        let text = ns.to_string();
        if text.len() > MAX_PASTE {
            eprintln!("owlterm: clipboard larger than {MAX_PASTE} bytes, not pasted");
            return;
        }
        let _ = self.net.send(ClientMsg::Paste(text));
    }

    fn present(
        &mut self,
        canvas: &Canvas,
        _damage: &[render::Rect],
        _logical_size: (u32, u32),
        alpha: u8,
        blur: bool,
    ) -> bool {
        let opaque = alpha == 255;
        self.window.setOpaque(opaque);
        if opaque {
            self.window.setBackgroundColor(Some(&NSColor::blackColor()));
            self.effect_view.setHidden(true);
        } else {
            self.window.setBackgroundColor(Some(&NSColor::clearColor()));
            self.effect_view.setHidden(!blur);
        }

        let (width, height) = (canvas.width as usize, canvas.height as usize);
        if width == 0 || height == 0 {
            return false;
        }
        let bytes: &[u8] = bytemuck_u32_to_u8(&canvas.px);
        let cf_data = CFData::from_bytes(bytes);
        let Some(provider) = CGDataProvider::with_cf_data(Some(&cf_data)) else {
            return false;
        };
        let Some(color_space) = CGColorSpace::new_device_rgb() else {
            return false;
        };
        let alpha_info = if opaque {
            CGImageAlphaInfo::NoneSkipFirst
        } else {
            CGImageAlphaInfo::PremultipliedFirst
        };
        let bitmap_info = CGBitmapInfo(alpha_info.0 | CGImageByteOrderInfo::Order32Little.0);
        let image = unsafe {
            CGImage::new(
                width,
                height,
                8,
                32,
                width * 4,
                Some(&color_space),
                bitmap_info,
                Some(&provider),
                std::ptr::null(),
                false,
                objc2_core_graphics::CGColorRenderingIntent::RenderingIntentDefault,
            )
        };
        if let (Some(img), Some(layer)) = (image, self.view.layer()) {
            let scale = self.window.backingScaleFactor();
            layer.setContentsScale(scale);
            let obj: &AnyObject = unsafe { &*((&*img) as *const CGImage).cast::<AnyObject>() };
            unsafe {
                layer.setContents(Some(obj));
            }
        }
        false
    }

    fn schedule_timer(&mut self, kind: TimerKind, after: Duration) -> bool {
        let queue = DispatchQueue::main();
        if after.is_zero() {
            queue.exec_async(move || {
                let _ = with_state(|state| {
                    state.core.on_timer(kind, state.mods, &mut state.platform);
                });
            });
            return true;
        }
        let when = dispatch2::DispatchTime::try_from(after).unwrap_or(dispatch2::DispatchTime::NOW);
        let _ = queue.after(when, move || {
            let _ = with_state(|state| {
                state.core.on_timer(kind, state.mods, &mut state.platform);
            });
        });
        true
    }

    fn start_config_poll(&mut self, interval: Duration) -> Result<()> {
        if self.config_poll_started.replace(true) {
            return Ok(());
        }
        schedule_config_poll(interval);
        Ok(())
    }
}

fn schedule_config_poll(interval: Duration) {
    let when = dispatch2::DispatchTime::try_from(interval).unwrap_or(dispatch2::DispatchTime::NOW);
    let _ = DispatchQueue::main().after(when, move || {
        let alive = with_state(|state| {
            state.core.on_config_poll(&mut state.platform);
            !state.core.exit
        })
        .unwrap_or(false);
        if alive {
            schedule_config_poll(interval);
        }
    });
}

fn bytemuck_u32_to_u8(slice: &[u32]) -> &[u8] {
    // SAFETY: u32 has no padding and any byte sequence is valid for u8.
    unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), std::mem::size_of_val(slice)) }
}

pub struct WindowOpts {
    pub title: String,
}

pub fn run_loop(
    mtm: MainThreadMarker,
    init: Init,
    net_rx: mpsc::UnboundedReceiver<NetEvent>,
    opts: WindowOpts,
) -> Result<()> {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    setup_menu(mtm, &app);

    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::Resizable;
    let frame = NSRect::new(NSPoint::new(100.0, 100.0), NSSize::new(800.0, 600.0));
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            mtm.alloc::<NSWindow>(),
            frame,
            style,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    window.setTitle(&NSString::from_str(&opts.title));
    window.setMinSize(NSSize::new(200.0, 120.0));

    let bounds = window.contentView().map_or(frame, |v| v.bounds());
    let container = NSView::initWithFrame(mtm.alloc::<NSView>(), bounds);
    container.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );

    let effect_view = NSVisualEffectView::initWithFrame(mtm.alloc::<NSVisualEffectView>(), bounds);
    effect_view.setMaterial(NSVisualEffectMaterial::UnderWindowBackground);
    effect_view.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    effect_view.setState(NSVisualEffectState::Active);
    effect_view.setHidden(true);
    effect_view.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    container.addSubview(&effect_view);

    let view = OwltermView::new(mtm, bounds);
    view.setWantsLayer(true);
    view.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    let tracking_opts = NSTrackingAreaOptions::MouseMoved
        | NSTrackingAreaOptions::MouseEnteredAndExited
        | NSTrackingAreaOptions::ActiveInKeyWindow
        | NSTrackingAreaOptions::InVisibleRect;
    let tracking = unsafe {
        NSTrackingArea::initWithRect_options_owner_userInfo(
            mtm.alloc::<NSTrackingArea>(),
            bounds,
            tracking_opts,
            Some(&view),
            None,
        )
    };
    view.addTrackingArea(&tracking);
    container.addSubview(&view);
    window.setContentView(Some(&container));

    let delegate = OwltermWindowDelegate::new(mtm);
    window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

    let net = init.net.clone();
    let core = AppCore::new(init)?;
    let mut platform = MacosPlatform {
        mtm,
        window: window.clone(),
        view: view.clone(),
        effect_view,
        net,
        config_poll_started: Cell::new(false),
    };
    platform.start_config_poll(CONFIG_POLL)?;

    let scale = window.backingScaleFactor();
    let content_size = view.bounds().size;
    let mut state = AppState {
        core,
        platform,
        net_rx,
        mods: Mods::default(),
        raw_flags: 0,
        marked_text: String::new(),
        text_inserted: false,
        terminated: false,
    };
    state.core.on_scale(scale, &mut state.platform);
    state.core.on_configure(
        (
            Some(content_size.width.max(1.0) as u32),
            Some(content_size.height.max(1.0) as u32),
        ),
        &mut state.platform,
    );
    state.core.on_focus(true, &mut state.platform);

    let shared = Rc::new(RefCell::new(state));
    ACTIVE_STATE.with(|slot| *slot.borrow_mut() = Some(shared));

    window.makeFirstResponder(Some(&view));
    window.makeKeyAndOrderFront(None);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    app.run();

    ACTIVE_STATE.with(|slot| *slot.borrow_mut() = None);
    drop(delegate);
    Ok(())
}

fn setup_menu(mtm: MainThreadMarker, app: &NSApplication) {
    let menubar = NSMenu::new(mtm);
    let app_item = NSMenuItem::new(mtm);
    let app_menu = NSMenu::new(mtm);
    unsafe {
        let quit_item = NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc::<NSMenuItem>(),
            &NSString::from_str("Quit owlterm"),
            Some(sel!(terminate:)),
            &NSString::from_str("q"),
        );
        app_menu.addItem(&quit_item);
        let hide_item = NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc::<NSMenuItem>(),
            &NSString::from_str("Hide owlterm"),
            Some(sel!(hide:)),
            &NSString::from_str("h"),
        );
        app_menu.addItem(&hide_item);
    }
    app_item.setSubmenu(Some(&app_menu));
    menubar.addItem(&app_item);
    app.setMainMenu(Some(&menubar));
}

fn event_mods(event: &NSEvent, option_mode: super::config::OptionAsAlt) -> (Mods, usize) {
    let flags = event.modifierFlags();
    let raw = flags.0;
    let mods = Mods {
        shift: flags.contains(NSEventModifierFlags::Shift),
        ctrl: flags.contains(NSEventModifierFlags::Control),
        alt: keyboard::option_is_alt(option_mode, raw),
        logo: flags.contains(NSEventModifierFlags::Command),
        caps_lock: flags.contains(NSEventModifierFlags::CapsLock),
        num_lock: false,
    };
    (mods, raw)
}

fn handle_mouse_moved(view: &NSView, event: &NSEvent) {
    let pos = view_pos(view, event);
    let _ = with_state(|state| {
        let (mods, raw) = event_mods(event, state.core.option_as_alt());
        state.mods = mods;
        state.raw_flags = raw;
        state.core.on_pointer_move(pos, mods, &mut state.platform);
    });
}

fn view_pos(view: &NSView, event: &NSEvent) -> (f64, f64) {
    let loc = event.locationInWindow();
    let pt = view.convertPoint_fromView(loc, None);
    (pt.x, pt.y)
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "OwltermWindowDelegate"]
    struct OwltermWindowDelegate;

    unsafe impl NSObjectProtocol for OwltermWindowDelegate {}

    unsafe impl NSWindowDelegate for OwltermWindowDelegate {
        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            let _ = with_state(|state| {
                let size = state.platform.view.bounds().size;
                state.core.on_configure(
                    (
                        Some(size.width.max(1.0) as u32),
                        Some(size.height.max(1.0) as u32),
                    ),
                    &mut state.platform,
                );
            });
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            let _ = with_state(|state| {
                state.core.on_close_requested();
                state.terminate();
            });
        }

        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &NSNotification) {
            let _ = with_state(|state| {
                state.core.on_focus(true, &mut state.platform);
            });
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            let _ = with_state(|state| {
                state.core.on_focus(false, &mut state.platform);
            });
        }

        #[unsafe(method(windowDidChangeBackingProperties:))]
        fn window_did_change_backing_properties(&self, _notification: &NSNotification) {
            let _ = with_state(|state| {
                let scale = state.platform.window.backingScaleFactor();
                state.core.on_scale(scale, &mut state.platform);
            });
        }
    }
);

impl OwltermWindowDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![mtm.alloc::<Self>(), init] }
    }
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "OwltermView"]
    struct OwltermView;

    impl OwltermView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            handle_mouse_moved(self, event);
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, event: &NSEvent) {
            let pos = view_pos(self, event);
            let _ = with_state(|state| {
                let (mods, raw) = event_mods(event, state.core.option_as_alt());
                state.mods = mods;
                state.raw_flags = raw;
                state.core.on_pointer_enter(pos, mods, &mut state.platform);
            });
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, event: &NSEvent) {
            let _ = with_state(|state| {
                let (mods, raw) = event_mods(event, state.core.option_as_alt());
                state.mods = mods;
                state.raw_flags = raw;
                state.core.on_pointer_leave(mods, &mut state.platform);
            });
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let pos = view_pos(self, event);
            let time = (event.timestamp() * 1000.0) as u32;
            let _ = with_state(|state| {
                let (mods, raw) = event_mods(event, state.core.option_as_alt());
                state.mods = mods;
                state.raw_flags = raw;
                state
                    .core
                    .on_pointer_press(pos, time, MouseButton::Left, mods, &mut state.platform);
            });
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let pos = view_pos(self, event);
            let _ = with_state(|state| {
                let (mods, raw) = event_mods(event, state.core.option_as_alt());
                state.mods = mods;
                state.raw_flags = raw;
                state
                    .core
                    .on_pointer_release(pos, MouseButton::Left, mods, &mut state.platform);
            });
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            handle_mouse_moved(self, event);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            let pos = view_pos(self, event);
            let time = (event.timestamp() * 1000.0) as u32;
            let _ = with_state(|state| {
                let (mods, raw) = event_mods(event, state.core.option_as_alt());
                state.mods = mods;
                state.raw_flags = raw;
                state
                    .core
                    .on_pointer_press(pos, time, MouseButton::Right, mods, &mut state.platform);
            });
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            let pos = view_pos(self, event);
            let _ = with_state(|state| {
                let (mods, raw) = event_mods(event, state.core.option_as_alt());
                state.mods = mods;
                state.raw_flags = raw;
                state
                    .core
                    .on_pointer_release(pos, MouseButton::Right, mods, &mut state.platform);
            });
        }

        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            handle_mouse_moved(self, event);
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            if event.buttonNumber() != 2 {
                return;
            }
            let pos = view_pos(self, event);
            let time = (event.timestamp() * 1000.0) as u32;
            let _ = with_state(|state| {
                let (mods, raw) = event_mods(event, state.core.option_as_alt());
                state.mods = mods;
                state.raw_flags = raw;
                state.core.on_pointer_press(
                    pos,
                    time,
                    MouseButton::Middle,
                    mods,
                    &mut state.platform,
                );
            });
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            if event.buttonNumber() != 2 {
                return;
            }
            let pos = view_pos(self, event);
            let _ = with_state(|state| {
                let (mods, raw) = event_mods(event, state.core.option_as_alt());
                state.mods = mods;
                state.raw_flags = raw;
                state.core.on_pointer_release(
                    pos,
                    MouseButton::Middle,
                    mods,
                    &mut state.platform,
                );
            });
        }

        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            handle_mouse_moved(self, event);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let pos = view_pos(self, event);
            let dy = -event.scrollingDeltaY();
            let delta = if event.hasPreciseScrollingDeltas() {
                ScrollDelta::Pixels(dy)
            } else {
                ScrollDelta::Lines(dy)
            };
            let _ = with_state(|state| {
                let (mods, raw) = event_mods(event, state.core.option_as_alt());
                state.mods = mods;
                state.raw_flags = raw;
                state.core.on_pointer_scroll(pos, delta, mods);
            });
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let keycode = event.keyCode();
            let action = if event.isARepeat() {
                KeyAction::Repeat
            } else {
                KeyAction::Press
            };
            let (mods, raw) = with_state(|state| {
                let pair = event_mods(event, state.core.option_as_alt());
                state.mods = pair.0;
                state.raw_flags = pair.1;
                state.text_inserted = false;
                pair
            })
            .unwrap_or_default();
            let _ = raw;

            let unshifted = event
                .charactersByApplyingModifiers(NSEventModifierFlags::empty())
                .map(|s| s.to_string())
                .unwrap_or_default();
            let shifted = event
                .charactersByApplyingModifiers(NSEventModifierFlags::Shift)
                .map(|s| s.to_string())
                .and_then(|s| s.chars().next());
            let named = keyboard::named_key(keycode);
            let shortcut_key = match named {
                Some((n, _)) => Some(Key::Named(n)),
                None => unshifted.chars().next().map(Key::Char),
            };

            // Let Cmd / Ctrl+Shift shortcuts run before IME interpretation.
            if let Some(sk) = shortcut_key
                && super::shortcuts::match_shortcut(sk, mods).is_some()
            {
                let _ = with_state(|state| {
                    state
                        .core
                        .on_key(u32::from(keycode), action, Some(sk), mods, None, &mut state.platform);
                });
                return;
            }

            let bypass_ime = (mods.ctrl && !mods.logo) || mods.alt;
            if !bypass_ime && named.is_none() {
                let array = NSArray::from_slice(&[event]);
                self.interpretKeyEvents(&array);
                let inserted = with_state(|state| state.text_inserted).unwrap_or(false);
                if inserted {
                    return;
                }
            }

            let input = make_key_input(keycode, action, mods, &unshifted, shifted);
            let _ = with_state(|state| {
                state
                    .core
                    .on_key(u32::from(keycode), action, shortcut_key, mods, input, &mut state.platform);
            });
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            let keycode = event.keyCode();
            let unshifted = event
                .charactersByApplyingModifiers(NSEventModifierFlags::empty())
                .map(|s| s.to_string())
                .unwrap_or_default();
            let shifted = event
                .charactersByApplyingModifiers(NSEventModifierFlags::Shift)
                .map(|s| s.to_string())
                .and_then(|s| s.chars().next());
            let _ = with_state(|state| {
                let (mods, raw) = event_mods(event, state.core.option_as_alt());
                state.mods = mods;
                state.raw_flags = raw;
                let input = make_key_input(keycode, KeyAction::Release, mods, &unshifted, shifted);
                state.core.on_key(
                    u32::from(keycode),
                    KeyAction::Release,
                    None,
                    mods,
                    input,
                    &mut state.platform,
                );
            });
        }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            let keycode = event.keyCode();
            let _ = with_state(|state| {
                let (mods, raw) = event_mods(event, state.core.option_as_alt());
                state.mods = mods;
                state.raw_flags = raw;
                let _ = keycode;
            });
        }
    }

    unsafe impl NSObjectProtocol for OwltermView {}

    unsafe impl NSTextInputClient for OwltermView {
        #[unsafe(method(insertText:replacementRange:))]
        fn insert_text_replacement_range(&self, string: &AnyObject, _replacement_range: NSRange) {
            let text = extract_text(string);
            let _ = with_state(|state| {
                state.marked_text.clear();
                state.text_inserted = true;
                if text.is_empty() {
                    return;
                }
                let key = text.chars().next().map_or(Key::Char(' '), Key::Char);
                let input = KeyInput {
                    key,
                    shifted: None,
                    keypad: false,
                    mods: state.mods,
                    action: KeyAction::Press,
                    text,
                };
                state
                    .core
                    .on_key(0, KeyAction::Press, None, state.mods, Some(input), &mut state.platform);
            });
        }

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        fn set_marked_text(
            &self,
            string: &AnyObject,
            _selected_range: NSRange,
            _replacement_range: NSRange,
        ) {
            let text = extract_text(string);
            let _ = with_state(|state| {
                state.marked_text = text;
                state.text_inserted = true;
            });
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            let _ = with_state(|state| {
                state.marked_text.clear();
            });
        }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool {
            with_state(|state| !state.marked_text.is_empty()).unwrap_or(false)
        }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            with_state(|state| {
                if state.marked_text.is_empty() {
                    NSRange::new(usize::MAX, 0)
                } else {
                    NSRange::new(0, state.marked_text.encode_utf16().count())
                }
            })
            .unwrap_or_else(|| NSRange::new(usize::MAX, 0))
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange {
            NSRange::new(usize::MAX, 0)
        }

        #[unsafe(method_id(validAttributesForMarkedText))]
        fn valid_attributes_for_marked_text(&self) -> Retained<NSArray<NSString>> {
            NSArray::new()
        }

        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        fn attributed_substring(
            &self,
            _range: NSRange,
            _actual_range: *mut NSRange,
        ) -> Option<Retained<NSAttributedString>> {
            None
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index_for_point(&self, _point: NSPoint) -> usize {
            0
        }

        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        fn first_rect_for_character_range(
            &self,
            _range: NSRange,
            _actual_range: *mut NSRange,
        ) -> NSRect {
            with_state(|state| {
                let (x, y, w, h) = state.core.cursor_rect_logical();
                let view_rect = NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
                let win_rect = state.platform.view.convertRect_toView(view_rect, None);
                state.platform.window.convertRectToScreen(win_rect)
            })
            .unwrap_or(NSRect::new(NSPoint::ZERO, NSSize::ZERO))
        }
    }
);

impl OwltermView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this: Allocated<Self> = mtm.alloc();
        unsafe { msg_send![this, initWithFrame: frame] }
    }
}

fn extract_text(string: &AnyObject) -> String {
    if let Some(ns) = string.downcast_ref::<NSString>() {
        ns.to_string()
    } else if let Some(attr) = string.downcast_ref::<NSAttributedString>() {
        attr.string().to_string()
    } else {
        String::new()
    }
}

fn make_key_input(
    keycode: u16,
    action: KeyAction,
    mods: Mods,
    unshifted: &str,
    shifted: Option<char>,
) -> Option<KeyInput> {
    let keypad = keyboard::is_keypad(keycode);
    let key = match keyboard::named_key(keycode) {
        Some((named, _)) => Key::Named(named),
        None => Key::Char(unshifted.chars().next()?),
    };
    let text = if action == KeyAction::Release {
        String::new()
    } else if let Some(ctrl) = keyboard::ctrl_text(key, mods) {
        ctrl
    } else {
        match key {
            Key::Char(c) if !mods.ctrl && !mods.logo => {
                if mods.shift {
                    shifted.unwrap_or(c).to_string()
                } else {
                    c.to_string()
                }
            }
            _ => String::new(),
        }
    };
    Some(KeyInput {
        key,
        shifted: if keypad { None } else { shifted },
        keypad,
        mods,
        action,
        text,
    })
}

// Keep unused imports quiet while allowing `CGRect`/`CGPoint`/`CGSize`/`CALayer`
// to be explicitly referenced in feature checks.
const _: fn() = || {
    let _ = (
        std::any::type_name::<CGPoint>,
        std::any::type_name::<CGRect>,
        std::any::type_name::<CGSize>,
        std::any::type_name::<CALayer>,
        NonNull::<u8>::dangling,
    );
};
