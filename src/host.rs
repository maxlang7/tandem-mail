//! Wayland window. GTK owns the surface so the HTML reader is a real child
//! widget: GTK draws WebKit's output over egui, and egui does not copy pixels.

use std::{
    cell::{Cell, RefCell},
    ffi::{CString, c_void},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use egui_glow::Painter;
use glow::HasContext;
use gtk4::{
    glib::{self, Propagation},
    prelude::*,
};

use crate::{egui, momentum::Momentum};

pub struct Embed {
    pub overlay: gtk4::Overlay,
    pub wake: Rc<dyn Fn()>,
    pub focus_egui: Rc<dyn Fn()>,
    pub momentum: Rc<Momentum>,
}

pub fn run(
    build: impl FnOnce(&egui::Context, Embed) -> Box<dyn FnMut(&egui::Context)>,
) -> Result<()> {
    // A parent environment may pin GDK to X11. Drop that so init cannot fall back.
    unsafe {
        if std::env::var_os("GDK_BACKEND").is_some_and(|backend| backend != "wayland") {
            std::env::remove_var("GDK_BACKEND");
        }
    }
    glib::set_prgname(Some("io.tandem_mail.TandemMail"));
    gtk4::gdk::set_allowed_backends("wayland");
    gtk4::init().context("GTK could not start")?;
    let display = gtk4::gdk::Display::default().context("Wayland is unavailable")?;
    ensure!(
        display.backend().is_wayland(),
        "Tandem Mail requires a Wayland session"
    );

    let window = gtk4::Window::new();
    window.set_title(Some("Tandem Mail"));
    window.set_default_size(1320, 840);
    window.set_size_request(780, 520);
    let overlay = gtk4::Overlay::new();
    let area = gtk4::GLArea::new();
    area.set_required_version(3, 2);
    area.set_has_depth_buffer(false);
    area.set_has_stencil_buffer(false);
    area.set_hexpand(true);
    area.set_vexpand(true);
    area.set_focusable(true);
    overlay.set_child(Some(&area));
    window.set_child(Some(&overlay));

    let ctx = egui::Context::default();
    let events = Rc::new(RefCell::new(Vec::<egui::Event>::new()));
    let modifiers = Rc::new(Cell::new(egui::Modifiers::NONE));
    let focused = Rc::new(Cell::new(true));
    let started = Instant::now();
    // glib 0.22 dropped MainContext::channel. Repaint requests arrive from the
    // sync thread, so they go through a queue and a context wakeup. The loop
    // below drains the queue on this thread, which owns the widgets.
    let context = glib::MainContext::default();
    let (repaint_tx, repaint_rx) = std::sync::mpsc::channel();
    ctx.set_request_repaint_callback({
        let context = context.clone();
        move |info| {
            let _ = repaint_tx.send(Instant::now() + info.delay);
            context.wakeup();
        }
    });

    let clock = Rc::new(Clock {
        area: area.clone(),
        due: Cell::new(None),
    });

    let wake: Rc<dyn Fn()> = Rc::new({
        let area = area.clone();
        move || area.queue_render()
    });
    let focus_egui: Rc<dyn Fn()> = Rc::new({
        let area = area.clone();
        let wake = wake.clone();
        move || {
            area.grab_focus();
            wake();
        }
    });
    let momentum = Rc::new(Momentum::default());
    install_input(
        &window,
        &area,
        events.clone(),
        modifiers.clone(),
        focused.clone(),
        wake.clone(),
        &momentum,
    );

    let step = Rc::new(RefCell::new(Some(build(
        &ctx,
        Embed {
            overlay,
            wake,
            focus_egui,
            momentum: momentum.clone(),
        },
    ))));
    let painter: Rc<RefCell<Option<Painter>>> = Rc::new(RefCell::new(None));
    let cursor = Rc::new(Cell::new(None));
    let failed = Rc::new(Cell::new(false));
    let logged = Rc::new(Cell::new(false));
    area.connect_render({
        let ctx = ctx.clone();
        let events = events.clone();
        let modifiers = modifiers.clone();
        let focused = focused.clone();
        let step = step.clone();
        let painter = painter.clone();
        let cursor = cursor.clone();
        let failed = failed.clone();
        let logged = logged.clone();
        let momentum = momentum.clone();
        move |area, _| {
            if failed.get() {
                return Propagation::Stop;
            }
            area.make_current();
            if let Some(error) = area.error() {
                eprintln!("OpenGL: {error}");
                failed.set(true);
                return Propagation::Stop;
            }
            if painter.borrow().is_none() {
                match gpu_painter() {
                    Ok(created) => *painter.borrow_mut() = Some(created),
                    Err(error) => {
                        eprintln!("OpenGL: {error:#}");
                        failed.set(true);
                        return Propagation::Stop;
                    }
                }
            }
            // GTK sizes the GL buffer with the integer scale factor. Painting
            // with a larger scale clips to the buffer and the visible corner
            // looks zoomed in. Rebind in case GL setup detached it.
            area.attach_buffers();
            let logical = egui::vec2(area.width().max(1) as f32, area.height().max(1) as f32);
            let scale = buffer_scale(area);
            if !logged.get() && logical.x > 1. && logical.y > 1. {
                logged.set(true);
                let mut viewport = [0; 4];
                if let Some(painter) = painter.borrow().as_ref() {
                    unsafe {
                        painter
                            .gl()
                            .get_parameter_i32_slice(glow::VIEWPORT, &mut viewport);
                    }
                }
                eprintln!(
                    "tandem scale: widget {}x{} scale_factor {} surface {} viewport {}x{}+{}+{}",
                    logical.x,
                    logical.y,
                    area.scale_factor(),
                    surface_scale(area),
                    viewport[2],
                    viewport[3],
                    viewport[0],
                    viewport[1],
                );
            }
            let glide = momentum.step(false, Instant::now());
            if glide != 0. {
                events.borrow_mut().push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0., -glide),
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, logical)),
                time: Some(started.elapsed().as_secs_f64()),
                modifiers: modifiers.get(),
                events: std::mem::take(&mut events.borrow_mut()),
                focused: focused.get(),
                max_texture_side: painter.borrow().as_ref().map(Painter::max_texture_side),
                ..Default::default()
            };
            if let Some(info) = input.viewports.get_mut(&egui::ViewportId::ROOT) {
                info.native_pixels_per_point = Some(scale);
            }
            let full = {
                let mut ui = step.borrow_mut();
                let Some(ui) = ui.as_mut() else {
                    return Propagation::Stop;
                };
                ctx.run(input, |ctx| ui(ctx))
            };
            if momentum.active() {
                ctx.request_repaint();
            }
            let egui::FullOutput {
                platform_output,
                textures_delta,
                shapes,
                pixels_per_point,
                ..
            } = full;
            apply_output(area, &mut cursor.get(), platform_output);
            let screen_px = [
                (logical.x * pixels_per_point).round().max(1.) as u32,
                (logical.y * pixels_per_point).round().max(1.) as u32,
            ];
            let clipped = ctx.tessellate(shapes, pixels_per_point);
            let mut painter = painter.borrow_mut();
            let Some(painter) = painter.as_mut() else {
                return Propagation::Stop;
            };
            painter.clear(screen_px, [29. / 255., 32. / 255., 33. / 255., 1.]);
            painter.paint_and_update_textures(
                screen_px,
                pixels_per_point,
                &clipped,
                &textures_delta,
            );
            Propagation::Stop
        }
    });

    let running = Rc::new(Cell::new(true));
    window.connect_close_request({
        let running = running.clone();
        move |_| {
            running.set(false);
            Propagation::Stop
        }
    });
    window.present();
    area.grab_focus();
    area.queue_render();
    while running.get() {
        context.iteration(true);
        while let Ok(when) = repaint_rx.try_recv() {
            clock.request(when);
        }
    }
    step.borrow_mut().take();
    if let Some(mut painter) = painter.borrow_mut().take() {
        area.make_current();
        painter.destroy();
    }
    window.close();
    Ok(())
}

struct Clock {
    area: gtk4::GLArea,
    due: Cell<Option<Instant>>,
}

impl Clock {
    fn request(self: &Rc<Self>, at: Instant) {
        if at <= Instant::now() {
            self.due.set(None);
            self.area.queue_render();
            return;
        }
        if self.due.get().is_some_and(|due| due <= at) {
            return;
        }
        self.due.set(Some(at));
        let clock = self.clone();
        glib::timeout_add_local_once(at.saturating_duration_since(Instant::now()), move || {
            if clock
                .due
                .get()
                .is_some_and(|due| due <= Instant::now() + Duration::from_millis(2))
            {
                clock.due.set(None);
                clock.area.queue_render();
            }
        });
    }
}

fn surface_scale(widget: &impl gtk4::prelude::WidgetExt) -> f32 {
    widget
        .native()
        .and_then(|native| native.surface())
        .map(|surface| surface.scale() as f32)
        .filter(|scale| scale.is_finite() && *scale > 0.)
        .unwrap_or(1.)
}

/// Scale of the pixels GTK actually allocated for this `GLArea`.
fn buffer_scale(area: &gtk4::GLArea) -> f32 {
    let factor = area.scale_factor();
    if factor > 0 {
        factor as f32
    } else {
        surface_scale(area).max(1.)
    }
}

fn gpu_painter() -> Result<Painter> {
    let library = unsafe { libloading::Library::new("libEGL.so.1") }
        .or_else(|_| unsafe { libloading::Library::new("libEGL.so") })
        .context("OpenGL: libEGL is unavailable")?;
    let get_proc = *unsafe {
        library.get::<unsafe extern "C" fn(*const std::ffi::c_char) -> *const c_void>(
            b"eglGetProcAddress\0",
        )
    }
    .context("OpenGL: eglGetProcAddress is unavailable")?;
    std::mem::forget(library);
    let gl = Arc::new(unsafe {
        glow::Context::from_loader_function(|name| {
            CString::new(name)
                .ok()
                .map_or(std::ptr::null(), |symbol| get_proc(symbol.as_ptr()))
        })
    });
    Painter::new(gl, "", None, false).map_err(|error| anyhow::anyhow!("{error}"))
}

fn install_input(
    window: &gtk4::Window,
    area: &gtk4::GLArea,
    events: Rc<RefCell<Vec<egui::Event>>>,
    modifiers: Rc<Cell<egui::Modifiers>>,
    focused: Rc<Cell<bool>>,
    wake: Rc<dyn Fn()>,
    momentum: &Rc<Momentum>,
) {
    let im = gtk4::IMMulticontext::new();
    let keys = gtk4::EventControllerKey::new();
    im.set_client_widget(Some(area));
    im.connect_commit({
        let events = events.clone();
        let wake = wake.clone();
        move |_, text| {
            if !text.is_empty() {
                events
                    .borrow_mut()
                    .push(egui::Event::Text(text.to_string()));
                wake();
            }
        }
    });
    keys.connect_key_pressed({
        let events = events.clone();
        let modifiers = modifiers.clone();
        let wake = wake.clone();
        let im = im.clone();
        let momentum = momentum.clone();
        move |controller, key, _code, state| {
            momentum.stop();
            on_key(
                true, controller, &im, key, state, &events, &modifiers, &wake,
            );
            Propagation::Stop
        }
    });
    keys.connect_key_released({
        let events = events.clone();
        let modifiers = modifiers.clone();
        let wake = wake.clone();
        let im = im.clone();
        move |controller, key, _code, state| {
            on_key(
                false, controller, &im, key, state, &events, &modifiers, &wake,
            );
        }
    });
    area.add_controller(keys);

    let motion = gtk4::EventControllerMotion::new();
    motion.connect_motion({
        let events = events.clone();
        let wake = wake.clone();
        move |_, x, y| {
            events
                .borrow_mut()
                .push(egui::Event::PointerMoved(egui::pos2(x as f32, y as f32)));
            wake();
        }
    });
    motion.connect_leave({
        let events = events.clone();
        let wake = wake.clone();
        let momentum = momentum.clone();
        move |_| {
            momentum.enter_page();
            events.borrow_mut().push(egui::Event::PointerGone);
            wake();
        }
    });
    area.add_controller(motion);

    let click = gtk4::GestureClick::new();
    click.set_button(0);
    click.connect_pressed({
        let events = events.clone();
        let modifiers = modifiers.clone();
        let wake = wake.clone();
        let area = area.clone();
        let momentum = momentum.clone();
        move |gesture, _, x, y| {
            momentum.stop();
            area.grab_focus();
            pointer_button(true, gesture, x, y, &events, &modifiers, &wake);
        }
    });
    click.connect_released({
        let events = events.clone();
        let modifiers = modifiers.clone();
        let wake = wake.clone();
        move |gesture, _, x, y| {
            pointer_button(false, gesture, x, y, &events, &modifiers, &wake);
        }
    });
    area.add_controller(click);

    let scroll = scroll_controller(momentum, false, &wake);
    scroll.connect_scroll({
        let events = events.clone();
        let modifiers = modifiers.clone();
        let wake = wake.clone();
        let momentum = momentum.clone();
        move |controller, dx, dy| {
            momentum.stop();
            let unit = match controller.unit() {
                gtk4::gdk::ScrollUnit::Wheel => egui::MouseWheelUnit::Line,
                _ => egui::MouseWheelUnit::Point,
            };
            events.borrow_mut().push(egui::Event::MouseWheel {
                unit,
                delta: egui::vec2(-(dx as f32), -(dy as f32)),
                modifiers: modifiers.get(),
            });
            wake();
            Propagation::Stop
        }
    });
    area.add_controller(scroll);

    window.connect_is_active_notify({
        let events = events.clone();
        let modifiers = modifiers.clone();
        let focused = focused.clone();
        let wake = wake.clone();
        move |window| {
            let active = window.is_active();
            focused.set(active);
            if !active {
                modifiers.set(egui::Modifiers::NONE);
            }
            events.borrow_mut().push(egui::Event::WindowFocused(active));
            wake();
        }
    });
}

/// Reports the speed of a touchpad scroll when the fingers lift. Resting them on
/// the touchpad again stops the glide.
pub(crate) fn scroll_controller(
    momentum: &Rc<Momentum>,
    over_page: bool,
    wake: &Rc<dyn Fn()>,
) -> gtk4::EventControllerScroll {
    use gtk4::EventControllerScrollFlags as Flags;
    let scroll = gtk4::EventControllerScroll::new(Flags::BOTH_AXES | Flags::KINETIC);
    let begin = momentum.clone();
    scroll.connect_scroll_begin(move |_| begin.stop());
    let (glide, wake) = (momentum.clone(), wake.clone());
    scroll.connect_decelerate(move |_, _, speed| {
        glide.fling(speed as f32, over_page);
        wake();
    });
    scroll
}

fn on_key(
    pressed: bool,
    controller: &gtk4::EventControllerKey,
    im: &gtk4::IMMulticontext,
    key: gtk4::gdk::Key,
    state: gtk4::gdk::ModifierType,
    events: &Rc<RefCell<Vec<egui::Event>>>,
    modifiers: &Cell<egui::Modifiers>,
    wake: &Rc<dyn Fn()>,
) {
    let mods = mods_from(state);
    modifiers.set(mods);
    let named = key.name().and_then(|name| egui_key(name.as_str()));
    if pressed && mods.command && !mods.shift && !mods.alt {
        match named {
            Some(egui::Key::C) => {
                events.borrow_mut().push(egui::Event::Copy);
                wake();
                return;
            }
            Some(egui::Key::X) => {
                events.borrow_mut().push(egui::Event::Cut);
                wake();
                return;
            }
            Some(egui::Key::V) => {
                if let Some(widget) = controller.widget() {
                    paste(widget, events.clone(), wake.clone());
                }
                return;
            }
            _ => {}
        }
    }
    if let Some(key) = named {
        events.borrow_mut().push(egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: mods,
        });
    }
    // Deliver shortcuts even when GTK commits the same key as text.
    let consumed = controller
        .current_event()
        .is_some_and(|event| im.upcast_ref::<gtk4::IMContext>().filter_keypress(&event));
    if !consumed
        && pressed
        && !mods.ctrl
        && let Some(ch) = key.to_unicode()
        && !ch.is_control()
    {
        events.borrow_mut().push(egui::Event::Text(ch.to_string()));
    }
    wake();
}

fn pointer_button(
    pressed: bool,
    gesture: &gtk4::GestureClick,
    x: f64,
    y: f64,
    events: &RefCell<Vec<egui::Event>>,
    modifiers: &Cell<egui::Modifiers>,
    wake: &Rc<dyn Fn()>,
) {
    let Some(button) = pointer_button_id(gesture.current_button()) else {
        return;
    };
    let mods = mods_from(gesture.current_event_state());
    modifiers.set(mods);
    let mut queue = events.borrow_mut();
    queue.push(egui::Event::PointerMoved(egui::pos2(x as f32, y as f32)));
    queue.push(egui::Event::PointerButton {
        pos: egui::pos2(x as f32, y as f32),
        button,
        pressed,
        modifiers: mods,
    });
    drop(queue);
    wake();
}

fn pointer_button_id(button: u32) -> Option<egui::PointerButton> {
    Some(match button {
        1 => egui::PointerButton::Primary,
        2 => egui::PointerButton::Middle,
        3 => egui::PointerButton::Secondary,
        4 => egui::PointerButton::Extra1,
        5 => egui::PointerButton::Extra2,
        _ => return None,
    })
}

fn mods_from(state: gtk4::gdk::ModifierType) -> egui::Modifiers {
    let ctrl = state.contains(gtk4::gdk::ModifierType::CONTROL_MASK);
    egui::Modifiers {
        alt: state.contains(gtk4::gdk::ModifierType::ALT_MASK),
        ctrl,
        shift: state.contains(gtk4::gdk::ModifierType::SHIFT_MASK),
        command: ctrl,
        mac_cmd: false,
    }
}

pub(crate) fn egui_key(name: &str) -> Option<egui::Key> {
    let name = match name {
        "BackSpace" => "Backspace",
        "Page_Up" => "PageUp",
        "Page_Down" => "PageDown",
        "ISO_Left_Tab" => "Tab",
        "slash" => "/",
        "question" => "?",
        "space" => "Space",
        "KP_Enter" => "Enter",
        other => other,
    };
    egui::Key::from_name(name)
}

fn paste(widget: gtk4::Widget, events: Rc<RefCell<Vec<egui::Event>>>, wake: Rc<dyn Fn()>) {
    widget
        .display()
        .clipboard()
        .read_text_async(gtk4::gio::Cancellable::NONE, move |result| {
            if let Ok(Some(text)) = result {
                let text = text.replace("\r\n", "\n");
                if !text.is_empty() {
                    events.borrow_mut().push(egui::Event::Paste(text));
                    wake();
                }
            }
        });
}

fn apply_output(
    area: &gtk4::GLArea,
    cursor: &mut Option<egui::CursorIcon>,
    output: egui::PlatformOutput,
) {
    let egui::PlatformOutput {
        commands,
        cursor_icon,
        ..
    } = output;
    for command in commands {
        match command {
            egui::OutputCommand::CopyText(text) => area.display().clipboard().set_text(&text),
            egui::OutputCommand::CopyImage(_) => {}
            egui::OutputCommand::OpenUrl(url) => open_browser(&url.url),
        }
    }
    if *cursor == Some(cursor_icon) {
        return;
    }
    *cursor = Some(cursor_icon);
    let name = cursor_name(cursor_icon);
    if let Some(cursor) = gtk4::gdk::Cursor::from_name(name, None) {
        area.set_cursor(Some(&cursor));
    }
}

fn open_browser(url: &str) {
    for bin in ["brave", "brave-browser"] {
        if std::process::Command::new(bin).arg(url).spawn().is_ok() {
            return;
        }
    }
}

fn cursor_name(icon: egui::CursorIcon) -> &'static str {
    match icon {
        egui::CursorIcon::Default => "default",
        egui::CursorIcon::None => "none",
        egui::CursorIcon::ContextMenu => "context-menu",
        egui::CursorIcon::Help => "help",
        egui::CursorIcon::PointingHand => "pointer",
        egui::CursorIcon::Progress => "progress",
        egui::CursorIcon::Wait => "wait",
        egui::CursorIcon::Cell => "cell",
        egui::CursorIcon::Crosshair => "crosshair",
        egui::CursorIcon::Text => "text",
        egui::CursorIcon::VerticalText => "vertical-text",
        egui::CursorIcon::Alias => "alias",
        egui::CursorIcon::Copy => "copy",
        egui::CursorIcon::Move => "move",
        egui::CursorIcon::NoDrop => "no-drop",
        egui::CursorIcon::NotAllowed => "not-allowed",
        egui::CursorIcon::Grab => "grab",
        egui::CursorIcon::Grabbing => "grabbing",
        egui::CursorIcon::AllScroll => "all-scroll",
        egui::CursorIcon::ResizeHorizontal => "ew-resize",
        egui::CursorIcon::ResizeNeSw => "nesw-resize",
        egui::CursorIcon::ResizeNwSe => "nwse-resize",
        egui::CursorIcon::ResizeVertical => "ns-resize",
        egui::CursorIcon::ResizeEast => "e-resize",
        egui::CursorIcon::ResizeSouthEast => "se-resize",
        egui::CursorIcon::ResizeSouth => "s-resize",
        egui::CursorIcon::ResizeSouthWest => "sw-resize",
        egui::CursorIcon::ResizeWest => "w-resize",
        egui::CursorIcon::ResizeNorthWest => "nw-resize",
        egui::CursorIcon::ResizeNorth => "n-resize",
        egui::CursorIcon::ResizeNorthEast => "ne-resize",
        egui::CursorIcon::ResizeColumn => "col-resize",
        egui::CursorIcon::ResizeRow => "row-resize",
        egui::CursorIcon::ZoomIn => "zoom-in",
        egui::CursorIcon::ZoomOut => "zoom-out",
    }
}
