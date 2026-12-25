use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use egui::{self, Color32, Context, Id, Rect, Ui, scroll_area};
use gtk4::{gdk, glib, prelude::*};
use reqwest::Url;
use webkit6::prelude::*;
use webkit6::{
    ContextMenuAction, LoadEvent, NavigationPolicyDecision, NavigationType, NetworkSession,
    PolicyDecisionType, UserContentInjectedFrames, UserScript, UserScriptInjectionTime,
    UserStyleLevel, UserStyleSheet, WebView,
};

use crate::{html_mail::Document, message_body::web_url, ui::Theme};

type MessageKey = (String, String);
fn bridge_id() -> Id {
    Id::new("web-reader")
}
const WORLD: &str = "tandem-reader";

// The Wayland subsurface delivers the wheel to the page, not to GTK. The
// listener has to live in the page's own world so preventDefault runs.
// The outer egui scroll area owns the offset. A wheel still moves the
// document under the fixed-size view, which paints as an empty pane, so
// snap the document back to the attribute egui last wrote.
const INPUT_BRIDGE: &str = r#"(() => {
    if (window.tandemInputBridge) return;
    window.tandemInputBridge = true;
    const target = () => {
        const value = Number(document.documentElement && document.documentElement.getAttribute("data-tandem-scroll"));
        return Number.isFinite(value) ? value : 0;
    };
    let snapping = false;
    const snap = () => {
        if (snapping) return;
        const top = target();
        const root = document.scrollingElement || document.documentElement;
        if (!root || Math.abs((root.scrollTop || 0) - top) <= 1) return;
        snapping = true;
        root.scrollTop = top;
        window.scrollTo(0, top);
        snapping = false;
    };
    window.addEventListener("scroll", snap, true);
    const post = (delta) => {
        if (!delta || !Number.isFinite(delta)) return;
        window.webkit.messageHandlers.wheel.postMessage(String(delta));
    };
    window.addEventListener("wheel", (event) => {
        let delta = event.deltaY;
        if (event.deltaMode === 1) delta *= 48;
        else if (event.deltaMode === 2) delta *= window.innerHeight || 480;
        if (!delta) return;
        event.preventDefault();
        snap();
        post(delta);
    }, { capture: true, passive: false });
    window.addEventListener("keydown", (event) => {
        if (event.ctrlKey || event.altKey || event.metaKey || event.isComposing) return;
        let delta = 0;
        if (event.key === "ArrowDown") delta = 48;
        else if (event.key === "ArrowUp") delta = -48;
        else if ((event.key === "PageDown" || event.key === " ") && !event.shiftKey) delta = 520;
        else if (event.key === "PageUp" || (event.key === " " && event.shiftKey)) delta = -520;
        else return;
        event.preventDefault();
        snap();
        post(delta);
    }, { capture: true });
})();"#;

fn scroll_script(scroll_top: f32) -> String {
    format!(
        "document.documentElement.setAttribute('data-tandem-scroll', '{scroll_top}');
         window.scrollTo(0, {scroll_top});"
    )
}

#[derive(Clone, Copy)]
enum Layout {
    Loading,
    Ready(f32),
    Failed,
}

#[derive(Default, Clone)]
struct FrameState {
    layouts: HashMap<MessageKey, Layout>,
    bodies: Vec<Body>,
    scroll: Option<ScrollArea>,
}

#[derive(Clone)]
struct Body {
    id: MessageKey,
    document: Arc<Document>,
    theme: Theme,
    original_colors: bool,
    rect: Rect,
    clip: Rect,
}

#[derive(Clone, Copy)]
struct ScrollArea {
    id: Id,
    state: scroll_area::State,
    max_offset: f32,
    clip: Rect,
}

pub enum Display {
    Shown,
    Failed,
    Unavailable,
}

pub fn display(
    ui: &mut Ui,
    id: &MessageKey,
    document: Arc<Document>,
    theme: Theme,
    original_colors: bool,
) -> Display {
    let Some(layout) = ui.ctx().data(|data| {
        data.get_temp::<FrameState>(bridge_id())
            .map(|frame| frame.layouts.get(id).copied().unwrap_or(Layout::Loading))
    }) else {
        return Display::Unavailable;
    };
    let height = match layout {
        Layout::Loading => 120.,
        Layout::Ready(height) => height,
        Layout::Failed => return Display::Failed,
    };
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    if matches!(layout, Layout::Loading) && ui.is_rect_visible(rect) {
        egui::Spinner::new().paint_at(
            ui,
            Rect::from_center_size(rect.center(), egui::vec2(20., 20.)),
        );
    }
    ui.ctx().data_mut(|data| {
        data.get_temp_mut_or_default::<FrameState>(bridge_id())
            .bodies
            .push(Body {
                id: id.clone(),
                document,
                theme,
                original_colors,
                rect,
                clip: ui.clip_rect(),
            });
    });
    Display::Shown
}

pub fn register_scroll_area(ctx: &Context, area: &scroll_area::ScrollAreaOutput<()>) {
    ctx.data_mut(|data| {
        if let Some(mut frame) = data.get_temp::<FrameState>(bridge_id()) {
            frame.scroll = Some(ScrollArea {
                id: area.id,
                state: area.state,
                max_offset: area.content_size.y - area.inner_rect.height(),
                clip: area.inner_rect,
            });
            data.insert_temp(bridge_id(), frame);
        }
    });
}

pub struct Reader {
    views: HashMap<MessageKey, Page>,
    failed: Vec<MessageKey>,
    spare: Option<Page>,
    session: Option<NetworkSession>,
    overlay: gtk4::Overlay,
    input: Rc<Input>,
    wake: Rc<dyn Fn()>,
    focus_egui: Rc<dyn Fn()>,
    scroll_area: Option<ScrollArea>,
    reapply_scroll: bool,
}

#[derive(Default)]
struct Input {
    wheel: Cell<f32>,
    links: RefCell<Vec<Url>>,
    keys: RefCell<Vec<egui::Event>>,
}

impl Reader {
    pub fn new(overlay: &gtk4::Overlay, wake: Rc<dyn Fn()>, focus_egui: Rc<dyn Fn()>) -> Self {
        Self {
            views: HashMap::new(),
            failed: Vec::new(),
            spare: None,
            session: None,
            overlay: overlay.clone(),
            input: Rc::new(Input::default()),
            wake,
            focus_egui,
            scroll_area: None,
            reapply_scroll: false,
        }
    }

    pub fn begin_frame(&mut self, ctx: &Context) -> Vec<Url> {
        let delta = self.input.wheel.replace(0.);
        self.reapply_scroll = delta != 0.;
        if delta != 0.
            && let Some(area) = self.scroll_area
        {
            let mut state = area.state;
            state.offset.y = (state.offset.y + delta).clamp(0., area.max_offset.max(0.));
            state.store(ctx, area.id);
        }
        ctx.input_mut(|input| input.events.append(&mut self.input.keys.borrow_mut()));
        let layouts = self
            .views
            .iter()
            .map(|(id, page)| (id.clone(), page.layout.get()))
            .chain(self.failed.drain(..).map(|id| (id, Layout::Failed)))
            .collect();
        ctx.data_mut(|data| {
            data.insert_temp(
                bridge_id(),
                FrameState {
                    layouts,
                    ..Default::default()
                },
            )
        });
        self.input.links.take()
    }

    pub fn end_frame(reader: &Rc<RefCell<Self>>, ctx: &Context, covered: bool) {
        let Some(frame) = ctx.data_mut(|data| {
            let frame = data.get_temp::<FrameState>(bridge_id());
            data.remove::<FrameState>(bridge_id());
            frame
        }) else {
            return;
        };
        // GLArea renders during GTK snapshot. Changing sibling allocations
        // there makes GTK skip the HTML overlay for that frame.
        let reader = reader.clone();
        let ctx = ctx.clone();
        glib::idle_add_local_once(move || reader.borrow_mut().present(&ctx, frame, covered));
    }

    fn present(&mut self, ctx: &Context, frame: FrameState, covered: bool) {
        self.scroll_area = frame.scroll;
        let reapply = self.reapply_scroll;
        self.reapply_scroll = false;
        // Keep one WebKit view warm across thread changes. A thread can still
        // have several independently expanded messages.
        self.views
            .extract_if(|id, _| !frame.bodies.iter().any(|body| &body.id == id))
            .for_each(|(_, mut page)| {
                if self.spare.is_none() && matches!(page.layout.get(), Layout::Ready(_)) {
                    page.hide();
                    self.spare = Some(page);
                }
            });
        for body in frame.bodies {
            let mut visible = body.rect.intersect(body.clip);
            if let Some(area) = frame.scroll {
                visible = visible.intersect(area.clip);
            }
            if covered || !visible.is_positive() {
                if let Some(page) = self.views.get_mut(&body.id) {
                    page.hide();
                }
                continue;
            }
            let page = match self.views.entry(body.id.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let session = self
                        .session
                        .get_or_insert_with(NetworkSession::new_ephemeral);
                    let page = match self.spare.take() {
                        Some(mut page) => {
                            page.reset();
                            Ok(page)
                        }
                        None => Page::new(
                            &self.overlay,
                            session,
                            &self.input,
                            &self.wake,
                            &self.focus_egui,
                            ctx,
                        ),
                    };
                    match page {
                        Ok(page) => entry.insert(page),
                        Err(error) => {
                            eprintln!("HTML reader: {error:#}");
                            self.failed.push(body.id);
                            ctx.request_repaint();
                            continue;
                        }
                    }
                }
            };
            page.show(&body, visible, reapply);
        }
    }
}

// Clips the web view to the egui scroll area. Hidden widgets skip layout, so a
// page that is still measuring stays allocated and fully transparent.
struct Page {
    clip: gtk4::Fixed,
    view: WebView,
    layout: Rc<Cell<Layout>>,
    generation: Rc<Cell<u32>>,
    scroll_top: Rc<Cell<f32>>,
    wake: Rc<dyn Fn()>,
    loading_since: Option<Instant>,
    document: Option<Arc<Document>>,
    colors: Option<(bool, bool)>,
    bounds: Option<[i32; 4]>,
    visible: bool,
}

impl Page {
    fn new(
        overlay: &gtk4::Overlay,
        session: &NetworkSession,
        input: &Rc<Input>,
        wake: &Rc<dyn Fn()>,
        focus_egui: &Rc<dyn Fn()>,
        ctx: &Context,
    ) -> Result<Self> {
        let view = WebView::builder().network_session(session).build();
        view.set_focusable(true);
        view.set_focus_on_click(true);
        let settings = WebViewExt::settings(&view).context("WebKit settings unavailable")?;
        settings.set_enable_javascript_markup(false);
        settings.set_enable_dns_prefetching(false);
        settings.set_enable_developer_extras(false);
        settings.set_enable_webgl(false);
        settings.set_enable_webaudio(false);
        settings.set_enable_html5_local_storage(false);
        settings.set_allow_modal_dialogs(false);
        settings.set_javascript_can_open_windows_automatically(false);

        let clip = gtk4::Fixed::new();
        connect_input(&view, &clip, input, wake, focus_egui)?;
        let layout = Rc::new(Cell::new(Layout::Loading));
        let generation = Rc::new(Cell::new(0));
        let scroll_top = Rc::new(Cell::new(0.));
        connect_layout(&view, &layout, &generation, &scroll_top, ctx)?;
        clip.set_overflow(gtk4::Overflow::Hidden);
        clip.set_halign(gtk4::Align::Start);
        clip.set_valign(gtk4::Align::Start);
        clip.set_can_target(false);
        clip.set_visible(false);
        clip.put(&view, 0., 0.);
        overlay.add_overlay(&clip);
        Ok(Self {
            clip,
            view,
            layout,
            generation,
            scroll_top,
            wake: wake.clone(),
            loading_since: None,
            document: None,
            colors: None,
            bounds: None,
            visible: false,
        })
    }

    fn show(&mut self, body: &Body, visible: Rect, reapply: bool) {
        let edges = |rect: Rect| {
            [rect.left(), rect.top(), rect.right(), rect.bottom()].map(|point| point.round() as i32)
        };
        let clip = edges(visible);
        if clip[0] >= clip[2] || clip[1] >= clip[3] {
            self.hide();
            return;
        }
        // GtkFixed cannot clip a Wayland subsurface, so the view is exactly the
        // visible rectangle and the document moves with scrollTop.
        let scroll_top = (visible.top() - body.rect.top()).max(0.).round();
        let bounds_changed = self.bounds != Some(clip);
        if bounds_changed {
            let width = (clip[2] - clip[0]).max(1);
            let height = (clip[3] - clip[1]).max(1);
            let old_size = self
                .bounds
                .map(|bounds| (bounds[2] - bounds[0], bounds[3] - bounds[1]));
            self.clip.set_margin_start(clip[0]);
            self.clip.set_margin_top(clip[1]);
            // Resizing drops the Wayland surface. A same-size move must not
            // do that, and a real resize needs another frame before it paints.
            if old_size != Some((width, height)) {
                self.clip.set_size_request(width, height);
                self.view.set_size_request(width, height);
                let wake = self.wake.clone();
                glib::idle_add_local_once(move || wake());
            }
            self.bounds = Some(clip);
        }
        if self.colors != Some((body.theme.dark, body.original_colors)) {
            apply_colors(&self.view, body.theme, body.original_colors);
            self.colors = Some((body.theme.dark, body.original_colors));
        }
        let scroll_changed = self.scroll_top.replace(scroll_top) != scroll_top;
        if self
            .document
            .as_ref()
            .is_none_or(|document| !Arc::ptr_eq(document, &body.document))
        {
            self.generation.set(self.generation.get().wrapping_add(1));
            let html = body.document.html.replacen(
                "<!doctype html>",
                &format!(
                    r#"<!doctype html><meta name="tandem-layout" content="{}">"#,
                    self.generation.get()
                ),
                1,
            );
            self.view.load_html(&html, None);
            self.document = Some(body.document.clone());
            self.loading_since = Some(Instant::now());
        } else if (scroll_changed || bounds_changed || reapply) && !self.view.is_loading() {
            self.apply_scroll();
        }
        if matches!(self.layout.get(), Layout::Loading)
            && self
                .loading_since
                .is_some_and(|since| since.elapsed() >= Duration::from_secs(10))
        {
            self.layout.set(Layout::Failed);
        }
        let ready = matches!(self.layout.get(), Layout::Ready(_));
        // Keep the widget allocated while it measures. Fully transparent surfaces
        // are cheap for the compositor, and a hidden widget would report no height.
        self.clip.set_visible(true);
        self.clip.set_opacity(if ready { 1. } else { 0. });
        self.clip.set_can_target(ready);
        self.visible = ready;
    }

    fn reset(&mut self) {
        self.layout.set(Layout::Loading);
        self.document = None;
        self.scroll_top.set(0.);
    }

    fn apply_scroll(&self) {
        self.view.evaluate_javascript(
            &scroll_script(self.scroll_top.get()),
            Some(WORLD),
            None,
            gtk4::gio::Cancellable::NONE,
            |_| {},
        );
    }

    fn hide(&mut self) {
        if self.clip.is_visible() {
            self.clip.set_visible(false);
        }
        self.visible = false;
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        self.clip.unparent();
    }
}

fn connect_input(
    view: &WebView,
    clip: &gtk4::Fixed,
    input: &Rc<Input>,
    wake: &Rc<dyn Fn()>,
    focus_egui: &Rc<dyn Fn()>,
) -> Result<()> {
    let links = input.clone();
    let wake_for_links = wake.clone();
    view.connect_decide_policy(move |_, decision, kind| {
        if kind == PolicyDecisionType::Response {
            return false;
        }
        if let Some(policy) = decision.downcast_ref::<NavigationPolicyDecision>()
            && let Some(action) = policy.navigation_action()
            && let Some(uri) = action.request().and_then(|request| request.uri())
        {
            if kind == PolicyDecisionType::NavigationAction && uri == "about:blank" {
                decision.use_();
                return true;
            }
            if action.navigation_type() == NavigationType::LinkClicked
                && action.is_user_gesture()
                && let Some(url) = web_url(&uri)
            {
                links.links.borrow_mut().push(url);
                wake_for_links();
            }
        }
        decision.ignore();
        true
    });
    view.connect_context_menu(|_, menu, _| {
        for item in menu.items() {
            if !matches!(
                item.stock_action(),
                ContextMenuAction::Copy
                    | ContextMenuAction::CopyLinkToClipboard
                    | ContextMenuAction::SelectAll
            ) {
                menu.remove(&item);
            }
        }
        false
    });

    let wheel = input.clone();
    let wake_for_scroll = wake.clone();
    let scroll = gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::BOTH_AXES);
    scroll.set_propagation_phase(gtk4::PropagationPhase::Capture);
    scroll.connect_scroll(move |controller, _dx, dy| {
        let delta = match controller.unit() {
            gdk::ScrollUnit::Wheel => dy as f32 * 48.,
            _ => dy as f32,
        };
        wheel.wheel.set(wheel.wheel.get() + delta);
        wake_for_scroll();
        glib::Propagation::Stop
    });
    // Capture on the parent before WebKit can start its own scroll gesture.
    clip.add_controller(scroll);

    let focus = view.clone();
    let click = gtk4::GestureClick::new();
    click.set_button(0);
    click.connect_pressed(move |_, _, _, _| {
        focus.grab_focus();
    });
    view.add_controller(click);

    let input = input.clone();
    let wake_keys = wake.clone();
    let wheel_input = input.clone();
    let focus_egui = focus_egui.clone();
    let keys = gtk4::EventControllerKey::new();
    keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
    keys.connect_key_pressed(move |_, key, _, state| {
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        let alt = state.contains(gdk::ModifierType::ALT_MASK);
        let name = key.name();
        if ctrl
            && name
                .as_deref()
                .is_some_and(|key| matches!(key.to_ascii_lowercase().as_str(), "a" | "c"))
        {
            return glib::Propagation::Proceed;
        }
        if !ctrl && !alt {
            let delta = match name.as_deref() {
                Some("Down") => 48.,
                Some("Up") => -48.,
                Some("Page_Down" | "space") if !shift => 520.,
                Some("Page_Up" | "space") => -520.,
                _ => 0.,
            };
            if delta != 0. {
                input.wheel.set(input.wheel.get() + delta);
                wake_keys();
                // Stay in the message so the next Page Up or Page Down still scrolls it.
                return glib::Propagation::Stop;
            }
        }
        let Some(key) = name.as_deref().and_then(crate::host::egui_key) else {
            return glib::Propagation::Proceed;
        };
        input.keys.borrow_mut().push(egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                alt,
                ctrl,
                shift,
                command: ctrl,
                mac_cmd: false,
            },
        });
        focus_egui();
        glib::Propagation::Stop
    });
    clip.add_controller(keys);

    let Some(manager) = view.user_content_manager() else {
        anyhow::bail!("WebKit content manager unavailable");
    };
    let wake_for_page = wake.clone();
    manager.connect_script_message_received(Some("wheel"), move |_, value| {
        let delta = value.to_str().parse::<f32>().unwrap_or(0.);
        if delta.is_finite() && delta != 0. {
            wheel_input.wheel.set(wheel_input.wheel.get() + delta);
            wake_for_page();
        }
    });
    ensure!(
        manager.register_script_message_handler("wheel", None),
        "Could not set up HTML scroll input"
    );
    manager.add_script(&UserScript::new(
        INPUT_BRIDGE,
        UserContentInjectedFrames::TopFrame,
        UserScriptInjectionTime::Start,
        &[],
        &[],
    ));
    Ok(())
}

fn connect_layout(
    view: &WebView,
    layout: &Rc<Cell<Layout>>,
    generation: &Rc<Cell<u32>>,
    scroll_top: &Rc<Cell<f32>>,
    ctx: &Context,
) -> Result<()> {
    let manager = view
        .user_content_manager()
        .context("WebKit content manager unavailable")?;
    let layout_changed = layout.clone();
    let repaint = ctx.clone();
    let document_generation = generation.clone();
    manager.connect_script_message_received(Some("height"), move |_, value| {
        if let Some((generation, height)) = value.to_str().split_once(':')
            && generation.parse::<u32>() == Ok(document_generation.get())
            && let Ok(height) = height.parse::<f32>()
            && height.is_finite()
            && height > 0.
        {
            let height = height.clamp(16., 1_000_000.);
            if !matches!(layout_changed.get(), Layout::Ready(old) if old == height) {
                layout_changed.set(Layout::Ready(height));
                repaint.request_repaint();
            }
        }
    });
    ensure!(
        manager.register_script_message_handler("height", Some(WORLD)),
        "Could not set up HTML layout reporting"
    );
    let layout_loaded = layout.clone();
    let repaint = ctx.clone();
    let document_generation = generation.clone();
    let scroll_top = scroll_top.clone();
    view.connect_load_changed(move |view, event| {
        if event == LoadEvent::Finished {
            let layout = layout_loaded.clone();
            let repaint = repaint.clone();
            let expected_generation = document_generation.get();
            let generation = document_generation.clone();
            view.evaluate_javascript(
                &format!("document.documentElement.setAttribute('data-tandem-scroll', '{top}'); {}", r#"(() => {
                    const generation = document.querySelector('meta[name="tandem-layout"]')?.content;
                    if (!generation) return;
                    const root = () => document.scrollingElement || document.documentElement;
                    const report = () => {
                        // Root scrollHeight includes the viewport and would grow
                        // by the padding on every resize of a short email.
                        const height = Math.max(
                            1,
                            document.body ? document.body.offsetHeight : 0,
                            document.body ? document.body.scrollHeight : 0,
                        );
                        window.webkit.messageHandlers.height.postMessage(generation + ":" + Math.ceil(height + 16));
                    };
                    if (document.body) new ResizeObserver(report).observe(document.body);
                    const reflow = () => {
                        const top = Number(document.documentElement.getAttribute("data-tandem-scroll")) || 0;
                        root().scrollTop = top;
                        window.scrollTo(0, top);
                        report();
                    };
                    window.addEventListener("resize", reflow);
                    reflow();
                })();"#, top = scroll_top.get()),
                Some(WORLD), None, gtk4::gio::Cancellable::NONE,
                move |result| {
                    if let Err(error) = result && generation.get() == expected_generation {
                        eprintln!("HTML reader: {error}");
                        layout.set(Layout::Failed);
                        repaint.request_repaint();
                    }
                },
            );
        }
    });
    let layout_failed = layout.clone();
    let repaint = ctx.clone();
    view.connect_web_process_terminated(move |_, reason| {
        eprintln!("HTML reader: WebKit terminated ({reason:?})");
        layout_failed.set(Layout::Failed);
        repaint.request_repaint();
    });
    Ok(())
}

fn apply_colors(view: &WebView, theme: Theme, original: bool) {
    let css_color =
        |color: Color32| format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b());
    let mut css = String::from(
        "html { overflow-y: hidden !important; scrollbar-width: none !important; scroll-behavior: auto !important; }
         body { display: flow-root !important; }",
    );
    if original {
        css.push_str("html { color-scheme: light !important; }");
    } else {
        let scheme = if theme.dark { "dark" } else { "light" };
        let (background, text, link, border) = (
            css_color(theme.surface),
            css_color(theme.ink),
            css_color(theme.accent),
            css_color(theme.line),
        );
        css.push_str(&format!(
            "html {{ color-scheme: {scheme} !important; background: {background} !important; }}
             html * {{
                 color: {text} !important;
                 background-color: transparent !important;
                 border-color: {border} !important;
                 text-shadow: none !important;
                 box-shadow: none !important;
             }}
             html a, html a * {{ color: {link} !important; }}
             html :not(img) {{ background-image: none !important; }}"
        ));
    }
    if let Some(manager) = view.user_content_manager() {
        manager.remove_all_style_sheets();
        manager.add_style_sheet(&UserStyleSheet::new(
            &css,
            UserContentInjectedFrames::TopFrame,
            UserStyleLevel::User,
            &[],
            &[],
        ));
    }
    let background = if original {
        Color32::WHITE
    } else {
        theme.surface
    };
    view.set_background_color(&gdk::RGBA::new(
        f32::from(background.r()) / 255.,
        f32::from(background.g()) / 255.,
        f32::from(background.b()) / 255.,
        1.,
    ));
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        time::{Duration, Instant},
    };

    use anyhow::{Result, ensure};

    use super::*;

    #[test]
    #[ignore = "requires a Wayland session with WebKitGTK"]
    fn long_html_message_scrolls() -> Result<()> {
        fn wait_until(mut condition: impl FnMut() -> bool) -> Result<()> {
            let main = glib::MainContext::default();
            let deadline = Instant::now() + Duration::from_secs(8);
            while !condition() {
                ensure!(Instant::now() < deadline, "WebKit did not finish");
                if !main.iteration(false) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            Ok(())
        }

        gdk::set_allowed_backends("wayland");
        gtk4::init()?;
        let window = gtk4::Window::new();
        window.set_default_size(1000, 700);
        let overlay = gtk4::Overlay::new();
        window.set_child(Some(&overlay));
        window.present();
        let reader = Reader::new(&overlay, Rc::new(|| {}), Rc::new(|| {}));
        let ctx = Context::default();
        let session = NetworkSession::new_ephemeral();
        let mut view = Page::new(
            &reader.overlay,
            &session,
            &reader.input,
            &reader.wake,
            &reader.focus_egui,
            &ctx,
        )?;

        let raw = format!(
            "Content-Type: text/html\r\n\r\n<body style='margin:0;background:#fff'>{}<p>End of newsletter</p></body>",
            "<p style='height:100px;margin:0'>Newsletter section</p>".repeat(100),
        );
        let document = crate::html_mail::from_mime(raw.as_bytes(), |_| None).unwrap();
        let clip = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(450., 300.));
        let mut body = Body {
            id: ("demo".into(), "long".into()),
            document: Arc::new(document),
            theme: Theme::new(true),
            original_colors: false,
            rect: clip,
            clip,
        };
        view.show(&body, clip, false);
        wait_until(|| matches!(view.layout.get(), Layout::Ready(_)))?;
        let Layout::Ready(height) = view.layout.get() else {
            unreachable!()
        };
        assert!(height > 10_000.);
        let wheeled = Rc::new(Cell::new(false));
        let flag = wheeled.clone();
        view.view.evaluate_javascript(
            r#"document.documentElement.dispatchEvent(new WheelEvent("wheel", { deltaY: 96, deltaMode: 0, bubbles: true, cancelable: true })); "ok""#,
            None,
            None,
            gtk4::gio::Cancellable::NONE,
            move |value| flag.set(value.is_ok()),
        );
        wait_until(|| wheeled.get())?;
        let delta = reader.input.wheel.get();
        assert!((delta - 96.).abs() < 1., "wheel delta {delta}");
        reader.input.wheel.set(0.);
        let parked = Rc::new(RefCell::new(None));
        let result = parked.clone();
        view.view.evaluate_javascript(
            "String(scrollY)",
            None,
            None,
            gtk4::gio::Cancellable::NONE,
            move |value| *result.borrow_mut() = Some(value),
        );
        wait_until(|| parked.borrow().is_some())?;
        let parked = parked.take().unwrap()?.to_str().parse::<f64>()?;
        assert!(parked < 40., "wheel left the page at {parked}");
        body.rect.min.y = 300. - height;
        view.show(&body, clip, false);

        let measured = Rc::new(RefCell::new(None));
        let result = measured.clone();
        view.view.evaluate_javascript(
            r#"JSON.stringify({
                scroll: scrollY,
                viewport: innerHeight,
                bottom: document.querySelector("p:last-child").getBoundingClientRect().bottom,
                background: getComputedStyle(document.documentElement).backgroundColor
            })"#,
            Some(WORLD),
            None,
            gtk4::gio::Cancellable::NONE,
            move |value| *result.borrow_mut() = Some(value),
        );
        wait_until(|| measured.borrow().is_some())?;
        let result = measured.take().unwrap()?.to_str();
        let result: serde_json::Value = serde_json::from_str(&result)?;
        assert!(result["scroll"].as_f64().unwrap() > 8_200., "{result}");
        let viewport = result["viewport"].as_f64().unwrap();
        assert!(viewport > 100. && viewport <= 360., "{result}");
        assert_eq!(result["background"], "rgb(40, 40, 40)");
        body.rect.min.y = 0.;
        view.show(&body, clip, false);
        let restored = Rc::new(RefCell::new(None));
        let result = restored.clone();
        view.view.evaluate_javascript(
            "String(scrollY)",
            Some(WORLD),
            None,
            gtk4::gio::Cancellable::NONE,
            move |value| *result.borrow_mut() = Some(value),
        );
        wait_until(|| restored.borrow().is_some())?;
        assert_eq!(restored.take().unwrap()?.to_str(), "0");
        Ok(())
    }
}
