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
    PolicyDecisionType, UserContentInjectedFrames, UserStyleLevel, UserStyleSheet, WebView,
};

use crate::{html_mail::Document, message_body::web_url, ui::Theme};

type MessageKey = (String, String);
fn bridge_id() -> Id {
    Id::new("web-reader")
}
const WORLD: &str = "tandem-reader";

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
        }
    }

    pub fn begin_frame(&mut self, ctx: &Context) -> Vec<Url> {
        // GTK and the mail window share the UI thread.
        let main = glib::MainContext::default();
        for _ in 0..64 {
            if !main.iteration(false) {
                break;
            }
        }
        let delta = self.input.wheel.replace(0.);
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

    pub fn end_frame(&mut self, ctx: &Context, covered: bool) {
        let Some(frame) = ctx.data_mut(|data| {
            let frame = data.get_temp::<FrameState>(bridge_id());
            data.remove::<FrameState>(bridge_id());
            frame
        }) else {
            return;
        };
        self.scroll_area = frame.scroll;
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
            page.show(&body, visible);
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
    loading_since: Option<Instant>,
    document: Option<Arc<Document>>,
    colors: Option<(bool, bool)>,
    bounds: Option<([i32; 4], [i32; 4])>,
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
        let settings =
            WebViewExt::settings(&view).context("WebKit settings unavailable")?;
        settings.set_enable_javascript_markup(false);
        settings.set_enable_dns_prefetching(false);
        settings.set_enable_developer_extras(false);
        settings.set_enable_webgl(false);
        settings.set_enable_webaudio(false);
        settings.set_enable_html5_local_storage(false);
        settings.set_allow_modal_dialogs(false);
        settings.set_javascript_can_open_windows_automatically(false);

        connect_input(&view, input, wake, focus_egui);
        let layout = Rc::new(Cell::new(Layout::Loading));
        let generation = Rc::new(Cell::new(0));
        let scroll_top = Rc::new(Cell::new(0.));
        connect_layout(&view, &layout, &generation, &scroll_top, ctx)?;
        let clip = gtk4::Fixed::new();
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
            loading_since: None,
            document: None,
            colors: None,
            bounds: None,
            visible: false,
        })
    }

    fn show(&mut self, body: &Body, visible: Rect) {
        let edges = |rect: Rect| {
            [rect.left(), rect.top(), rect.right(), rect.bottom()].map(|point| point.round() as i32)
        };
        let clip = edges(visible);
        if clip[0] >= clip[2] || clip[1] >= clip[3] {
            self.hide();
            return;
        }
        // Allocate at most two reading panes of native content. The outer
        // scroll area can still represent the full document.
        let page_height = body.clip.height().max(480.);
        let view_height = body.rect.height().min(page_height * 2.);
        let visible_offset = visible.top() - body.rect.top();
        let section = (visible_offset / page_height).floor() * page_height;
        let scroll_top = section.min(body.rect.height() - view_height).max(0.);
        let mut viewport = body.rect;
        viewport.min.y += scroll_top;
        viewport.max.y = viewport.min.y + view_height;
        let rect = edges(viewport);
        if self.bounds != Some((rect, clip)) {
            let width = (clip[2] - clip[0]).max(1);
            let height = (clip[3] - clip[1]).max(1);
            self.clip.set_margin_start(clip[0]);
            self.clip.set_margin_top(clip[1]);
            self.clip.set_size_request(width, height);
            self.clip.move_(
                &self.view,
                (rect[0] - clip[0]) as f64,
                (rect[1] - clip[1]) as f64,
            );
            self.view.set_size_request(
                (rect[2] - rect[0]).max(1),
                (rect[3] - rect[1]).max(1),
            );
            self.bounds = Some((rect, clip));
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
        } else if scroll_changed && !self.view.is_loading() {
            self.view.evaluate_javascript(
                &format!("window.tandemScrollTop = {scroll_top}; window.scrollTo(window.scrollX, {scroll_top});"),
                Some(WORLD), None, gtk4::gio::Cancellable::NONE, |_| {},
            );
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
    input: &Rc<Input>,
    wake: &Rc<dyn Fn()>,
    focus_egui: &Rc<dyn Fn()>,
) {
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
    view.add_controller(scroll);

    let focus = view.clone();
    let click = gtk4::GestureClick::new();
    click.set_button(0);
    click.connect_pressed(move |_, _, _, _| {
        focus.grab_focus();
    });
    view.add_controller(click);

    let input = input.clone();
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
                focus_egui();
                return glib::Propagation::Stop;
            }
        }
        let Some(key) = name.as_deref().and_then(egui::Key::from_name) else {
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
    view.add_controller(keys);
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
                &format!("window.tandemScrollTop = {}; {}", scroll_top.get(), r#"(() => {
                    const generation = document.querySelector('meta[name="tandem-layout"]')?.content;
                    if (!generation) return;
                    const report = () => {
                        const height = Math.max(document.body.offsetHeight, document.body.scrollHeight);
                        window.webkit.messageHandlers.height.postMessage(generation + ":" + Math.ceil(height + 16));
                    };
                    new ResizeObserver(report).observe(document.body);
                    const reflow = () => {
                        window.scrollTo(window.scrollX, window.tandemScrollTop);
                        report();
                    };
                    window.addEventListener("resize", reflow);
                    reflow();
                })();"#),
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
        "html { overflow-y: hidden !important; scroll-behavior: auto !important; }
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
        view.show(&body, clip);
        wait_until(|| matches!(view.layout.get(), Layout::Ready(_)))?;
        let Layout::Ready(height) = view.layout.get() else {
            unreachable!()
        };
        assert!(height > 10_000.);
        body.rect.min.y = 300. - height;
        view.show(&body, clip);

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
        assert!(result["viewport"].as_f64().unwrap() <= 960., "{result}");
        assert_eq!(result["background"], "rgb(40, 40, 40)");
        Ok(())
    }
}
