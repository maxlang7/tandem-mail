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
    PolicyDecisionType, SnapshotOptions, SnapshotRegion, UserContentInjectedFrames, UserScript,
    UserScriptInjectionTime, UserStyleLevel, UserStyleSheet, WebView,
};

use crate::{html_mail::Document, message_body::web_url, momentum::Momentum, ui::Theme};

type MessageKey = (String, String);
fn bridge_id() -> Id {
    Id::new("web-reader")
}
const WORLD: &str = "tandem-reader";
const PAGE_SCRIPT: &str = include_str!("web_reader/page.js");
// Most pages are ready sooner, so a spinner would only flicker.
const SPINNER_DELAY: Duration = Duration::from_millis(300);

// The outer egui scroll area owns the offset. GTK takes the wheel before the
// page does, but a text selection or a focus change can still move the document
// under the fixed-size view. Snap it back to the attribute egui last wrote.
// The listener has to live in the page's own world so preventDefault runs.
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
    Slow,
    Ready(f32),
    Failed,
}

#[derive(Default, Clone)]
struct FrameState {
    layouts: HashMap<MessageKey, Layout>,
    heights: Arc<HashMap<MessageKey, f32>>,
    stills: HashMap<MessageKey, Still>,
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

// Menus are drawn below the live page, so it has to hide while one is open.
// This picture of the page takes its place.
#[derive(Clone)]
struct Still {
    texture: egui::TextureHandle,
    offset: egui::Vec2,
    size: egui::Vec2,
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

/// `alone` reserves the rest of the pane while loading, so the controls below
/// a single open message do not jump.
pub fn display(
    ui: &mut Ui,
    id: &MessageKey,
    document: Arc<Document>,
    theme: Theme,
    original_colors: bool,
    alone: bool,
) -> Display {
    let Some((layout, known, still)) = ui.ctx().data(|data| {
        data.get_temp::<FrameState>(bridge_id()).map(|frame| {
            (
                frame.layouts.get(id).copied().unwrap_or(Layout::Loading),
                frame.heights.get(id).copied(),
                frame.stills.get(id).cloned(),
            )
        })
    }) else {
        return Display::Unavailable;
    };
    let height = match layout {
        Layout::Loading | Layout::Slow => known.unwrap_or_else(|| {
            let rest = ui.clip_rect().bottom() - ui.cursor().top();
            if alone { rest.max(120.) } else { 120. }
        }),
        Layout::Ready(height) => height,
        Layout::Failed => return Display::Failed,
    };
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    if matches!(layout, Layout::Slow) && ui.is_rect_visible(rect) {
        let center = egui::pos2(rect.center().x, rect.top() + 60.);
        egui::Spinner::new().paint_at(ui, Rect::from_center_size(center, egui::vec2(20., 20.)));
    }
    if let Some(still) = still {
        ui.painter()
            .with_clip_rect(rect.intersect(ui.clip_rect()))
            .image(
                still.texture.id(),
                Rect::from_min_size(rect.min + still.offset, still.size),
                Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                Color32::WHITE,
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
    heights: Arc<HashMap<MessageKey, f32>>,
    covered: bool,
    // None means the picture failed and the page can only hide.
    stills: Rc<RefCell<HashMap<MessageKey, Option<Still>>>>,
    warmed: bool,
}

struct Input {
    momentum: Rc<Momentum>,
    wheel: Cell<f32>,
    links: RefCell<Vec<Url>>,
    keys: RefCell<Vec<egui::Event>>,
}

impl Reader {
    pub fn new(
        overlay: &gtk4::Overlay,
        wake: Rc<dyn Fn()>,
        focus_egui: Rc<dyn Fn()>,
        momentum: Rc<Momentum>,
    ) -> Self {
        Self {
            views: HashMap::new(),
            failed: Vec::new(),
            spare: None,
            session: None,
            overlay: overlay.clone(),
            input: Rc::new(Input {
                momentum,
                wheel: Cell::default(),
                links: RefCell::default(),
                keys: RefCell::default(),
            }),
            wake,
            focus_egui,
            scroll_area: None,
            reapply_scroll: false,
            heights: Arc::default(),
            covered: false,
            stills: Rc::default(),
            warmed: false,
        }
    }

    pub fn begin_frame(&mut self, ctx: &Context) -> Vec<Url> {
        let momentum = &self.input.momentum;
        let delta = self.input.wheel.replace(0.) + momentum.step(true, Instant::now());
        if self.scroll_area.is_none() && momentum.over_page() {
            momentum.stop();
        }
        self.reapply_scroll = delta != 0.;
        if delta != 0.
            && let Some(area) = self.scroll_area
        {
            // Two frames can run before `present`, so its copy may be stale.
            let mut state = scroll_area::State::load(ctx, area.id).unwrap_or(area.state);
            let wanted = state.offset.y + delta;
            state.offset.y = wanted.clamp(0., area.max_offset.max(0.));
            if state.offset.y != wanted {
                momentum.stop();
            }
            state.store(ctx, area.id);
        }
        ctx.input_mut(|input| input.events.append(&mut self.input.keys.borrow_mut()));
        let layouts = self
            .views
            .iter()
            .map(|(id, page)| (id.clone(), page.progress()))
            .chain(self.failed.drain(..).map(|id| (id, Layout::Failed)))
            .collect();
        // The previous frame dropped its copy, so this does not clone the map.
        let heights = Arc::make_mut(&mut self.heights);
        if heights.len() > 512 {
            heights.clear();
        }
        for (id, page) in &self.views {
            if let Layout::Ready(height) = page.layout.get() {
                heights.insert(id.clone(), height);
            }
        }
        let stills = self
            .stills
            .borrow()
            .iter()
            .filter_map(|(id, still)| Some((id.clone(), still.clone()?)))
            .collect();
        ctx.data_mut(|data| {
            data.insert_temp(
                bridge_id(),
                FrameState {
                    layouts,
                    heights: self.heights.clone(),
                    stills,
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
        // Run before the next redraw. A busy page would otherwise starve this and
        // leave the message behind the rest of the thread.
        let mut frame = Some(frame);
        glib::idle_add_local_full(glib::Priority::HIGH_IDLE, move || {
            if let Some(frame) = frame.take() {
                reader.borrow_mut().present(&ctx, frame, covered);
            }
            glib::ControlFlow::Break
        });
    }

    fn present(&mut self, ctx: &Context, frame: FrameState, covered: bool) {
        // A glide belongs to the thread it started in.
        if self.scroll_area.map(|area| area.id) != frame.scroll.map(|area| area.id) {
            self.input.momentum.stop();
        }
        self.scroll_area = frame.scroll;
        let reapply = self.reapply_scroll;
        self.reapply_scroll = false;
        let newly_covered = covered && !self.covered;
        self.covered = covered;
        // Keep one WebKit view warm across thread changes. A thread can still
        // have several independently expanded messages.
        self.views
            .extract_if(|id, _| !frame.bodies.iter().any(|body| &body.id == id))
            .for_each(|(_, mut page)| {
                if self.spare.is_none() && !matches!(page.layout.get(), Layout::Failed) {
                    page.hide();
                    self.spare = Some(page);
                }
            });
        if newly_covered || frame.bodies.is_empty() {
            self.stills.borrow_mut().clear();
        }
        if !self.warmed && frame.bodies.is_empty() {
            self.warmed = true;
            // Most mail is HTML, so start WebKit before the first message opens.
            if let Ok(page) = self.new_page(ctx) {
                page.view.load_html("", None);
                self.spare = Some(page);
            }
        }
        for body in frame.bodies {
            let pane = frame
                .scroll
                .map_or(body.clip, |area| body.clip.intersect(area.clip));
            let visible = body.rect.intersect(pane);
            if !visible.is_positive() {
                if let Some(page) = self.views.get_mut(&body.id) {
                    page.hide();
                }
                continue;
            }
            if covered {
                if let Some(page) = self.views.get_mut(&body.id)
                    && page.visible
                {
                    if newly_covered {
                        page.capture(&body, &self.stills, ctx);
                    } else if self.stills.borrow().contains_key(&body.id) {
                        page.hide();
                    }
                }
                continue;
            }
            if !self.views.contains_key(&body.id) {
                let page = match self.spare.take() {
                    Some(mut page) => {
                        page.reset();
                        Ok(page)
                    }
                    None => self.new_page(ctx),
                };
                match page {
                    Ok(page) => {
                        self.views.insert(body.id.clone(), page);
                    }
                    Err(error) => {
                        eprintln!("HTML reader: {error:#}");
                        self.failed.push(body.id);
                        ctx.request_repaint();
                        continue;
                    }
                }
            }
            if let Some(page) = self.views.get_mut(&body.id) {
                page.show(&body, pane, reapply, ctx);
            }
        }
    }

    fn new_page(&mut self, ctx: &Context) -> Result<Page> {
        // Related views share one web process. Mail cannot run scripts, so a
        // long thread does not need a process for every message.
        let related = self
            .views
            .values()
            .chain(&self.spare)
            .map(|page| page.view.clone())
            .next();
        let view = match related {
            Some(view) => WebView::builder().related_view(&view).build(),
            None => {
                let session = self
                    .session
                    .get_or_insert_with(NetworkSession::new_ephemeral);
                WebView::builder().network_session(session).build()
            }
        };
        Page::new(
            &self.overlay,
            view,
            &self.input,
            &self.wake,
            &self.focus_egui,
            ctx,
        )
    }
}

// What the page callbacks report back to the reader.
#[derive(Default)]
struct Signals {
    generation: Cell<u32>,
    scroll_top: Cell<f32>,
    options: RefCell<String>,
    wanted_images: RefCell<Vec<usize>>,
    crashes: Cell<u32>,
}

// Where the page sits inside its clip: offset, width, and height.
type Place = (i32, i32, i32);

// Clips the web view to the egui scroll area. Hidden widgets skip layout, so a
// page that is still measuring stays allocated and fully transparent.
struct Page {
    // Overlay children do not affect the size of the overlay, so the page can be
    // larger than the part of it that shows.
    clip: gtk4::Overlay,
    place: Rc<Cell<Place>>,
    view: WebView,
    layout: Rc<Cell<Layout>>,
    signals: Rc<Signals>,
    wake: Rc<dyn Fn()>,
    loading_since: Option<Instant>,
    document: Option<Arc<Document>>,
    colors: Option<(bool, bool)>,
    images: usize,
    crashes: u32,
    bounds: Option<[i32; 4]>,
    visible: bool,
}

impl Page {
    fn new(
        overlay: &gtk4::Overlay,
        view: WebView,
        input: &Rc<Input>,
        wake: &Rc<dyn Fn()>,
        focus_egui: &Rc<dyn Fn()>,
        ctx: &Context,
    ) -> Result<Self> {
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

        let clip = gtk4::Overlay::new();
        let place = Rc::new(Cell::new((0, 1, 1)));
        let position = place.clone();
        clip.connect_get_child_position(move |_, _| {
            let (y, width, height) = position.get();
            Some(gdk::Rectangle::new(0, y, width, height))
        });
        connect_input(&view, &clip, input, wake, focus_egui)?;
        let layout = Rc::new(Cell::new(Layout::Loading));
        let signals = Rc::new(Signals::default());
        connect_layout(&view, &layout, &signals, ctx)?;
        clip.set_overflow(gtk4::Overflow::Hidden);
        clip.set_halign(gtk4::Align::Start);
        clip.set_valign(gtk4::Align::Start);
        clip.set_can_target(false);
        clip.set_visible(false);
        clip.add_overlay(&view);
        overlay.add_overlay(&clip);
        Ok(Self {
            clip,
            place,
            view,
            layout,
            signals,
            wake: wake.clone(),
            loading_since: None,
            document: None,
            colors: None,
            images: 0,
            crashes: 0,
            bounds: None,
            visible: false,
        })
    }

    fn progress(&self) -> Layout {
        match self.layout.get() {
            Layout::Loading
                if self
                    .loading_since
                    .is_some_and(|since| since.elapsed() >= SPINNER_DELAY) =>
            {
                Layout::Slow
            }
            layout => layout,
        }
    }

    fn show(&mut self, body: &Body, pane: Rect, reapply: bool, ctx: &Context) {
        let edges = |rect: Rect| {
            [rect.left(), rect.top(), rect.right(), rect.bottom()].map(|point| point.round() as i32)
        };
        let clip = edges(body.rect.intersect(pane));
        if clip[0] >= clip[2] || clip[1] >= clip[3] {
            self.hide();
            return;
        }
        // The page is always as tall as the pane. Resizing it to the visible part
        // would lay it out and repaint it on every step while the top or bottom
        // of the message is on screen. There, only the widget moves. Between the
        // two ends it stays put and the document scrolls.
        let [_, top, _, bottom] = edges(body.rect);
        let [_, pane_top, _, pane_bottom] = edges(pane);
        let height = (pane_bottom - pane_top).max(1);
        let scroll = (pane_top - top).clamp(0, (bottom - top - height).max(0));
        let place = (top + scroll - clip[1], clip[2] - clip[0], height);
        let old = self.place.replace(place);
        if old != place {
            self.clip.queue_allocate();
        }
        let resized = (old.1, old.2) != (place.1, place.2);
        if resized {
            // A resize needs another frame before it paints.
            let wake = self.wake.clone();
            glib::idle_add_local_once(move || wake());
        }
        if self.bounds != Some(clip) {
            self.clip.set_margin_start(clip[0]);
            self.clip.set_margin_top(clip[1]);
            self.clip
                .set_size_request(clip[2] - clip[0], clip[3] - clip[1]);
            self.bounds = Some(clip);
        }
        let scroll_top = scroll as f32;
        let scroll_changed = self.signals.scroll_top.replace(scroll_top) != scroll_top;
        let colors = Some((body.theme.dark, body.original_colors));
        let crashed = std::mem::replace(&mut self.crashes, self.signals.crashes.get())
            != self.signals.crashes.get();
        if crashed
            || self.colors != colors
            || self
                .document
                .as_ref()
                .is_none_or(|document| !Arc::ptr_eq(document, &body.document))
        {
            self.colors = colors;
            self.load(body);
        } else if (scroll_changed || resized || reapply) && !self.view.is_loading() {
            self.run(&scroll_script(scroll_top));
        }
        if matches!(self.layout.get(), Layout::Loading)
            && self
                .loading_since
                .is_some_and(|since| since.elapsed() >= Duration::from_secs(10))
        {
            self.layout.set(Layout::Failed);
        }
        let ready = matches!(self.layout.get(), Layout::Ready(_));
        if !ready {
            // Ask on every frame. An earlier timer replaces a single request,
            // and a slow page would then stay blank without a spinner.
            ctx.request_repaint_after(SPINNER_DELAY + Duration::from_millis(20));
        } else if !self.visible {
            // Draw once more after the reveal in case WebKit's frame was late.
            self.view.queue_draw();
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if ready {
            let wanted = self.signals.wanted_images.take();
            if !wanted.is_empty() {
                wanted
                    .into_iter()
                    .for_each(|index| body.document.want_image(index));
                ctx.request_repaint();
            }
            let images = body.document.images_after(self.images);
            if !images.is_empty() {
                self.images += images.len();
                let images: Vec<_> = images.iter().map(|(i, uri)| (*i, uri.as_ref())).collect();
                if let Ok(images) = serde_json::to_string(&images) {
                    self.run(&format!("globalThis.tandemAddImages?.({images});"));
                }
            }
        }
        // Keep the widget allocated while it measures. Fully transparent surfaces
        // are cheap for the compositor, and a hidden widget would report no height.
        self.clip.set_visible(true);
        self.clip.set_opacity(if ready { 1. } else { 0. });
        self.clip.set_can_target(ready);
        self.visible = ready;
    }

    fn load(&mut self, body: &Body) {
        let generation = self.signals.generation.get().wrapping_add(1);
        self.signals.generation.set(generation);
        self.signals.wanted_images.take();
        self.images = 0;
        apply_colors(&self.view, body);
        let rgb = |color: Color32| [color.r(), color.g(), color.b()];
        let theme = body.theme;
        *self.signals.options.borrow_mut() = serde_json::json!({
            "generation": generation.to_string(),
            "original": body.original_colors,
            "dark": theme.dark,
            "colors": {
                "surface": rgb(theme.surface),
                "ink": rgb(theme.ink),
                "muted": rgb(theme.muted),
                "accent": rgb(theme.accent),
                "line": rgb(theme.line),
            },
        })
        .to_string();
        let html = body.document.html.replacen(
            "<!doctype html>",
            &format!(r#"<!doctype html><meta name="tandem-layout" content="{generation}">"#),
            1,
        );
        self.layout.set(Layout::Loading);
        self.view.load_html(&html, None);
        self.document = Some(body.document.clone());
        self.loading_since = Some(Instant::now());
    }

    fn reset(&mut self) {
        self.layout.set(Layout::Loading);
        self.document = None;
        self.signals.scroll_top.set(0.);
        self.signals.crashes.set(0);
        self.crashes = 0;
    }

    fn run(&self, script: &str) {
        self.view.evaluate_javascript(
            script,
            Some(WORLD),
            None,
            gtk4::gio::Cancellable::NONE,
            |_| {},
        );
    }

    fn capture(
        &self,
        body: &Body,
        stills: &Rc<RefCell<HashMap<MessageKey, Option<Still>>>>,
        ctx: &Context,
    ) {
        let (id, stills, ctx) = (body.id.clone(), stills.clone(), ctx.clone());
        let (_, width, height) = self.place.get();
        let offset = egui::vec2(0., self.signals.scroll_top.get());
        let size = egui::vec2(width as f32, height as f32);
        self.view.snapshot(
            SnapshotRegion::Visible,
            SnapshotOptions::empty(),
            gtk4::gio::Cancellable::NONE,
            move |result| {
                let still = result.ok().and_then(|picture| {
                    let image = color_image(&picture)?;
                    Some(Still {
                        texture: ctx.load_texture(
                            "web-reader-still",
                            image,
                            egui::TextureOptions::LINEAR,
                        ),
                        offset,
                        size,
                    })
                });
                stills.borrow_mut().insert(id, still);
                ctx.request_repaint();
            },
        );
    }

    fn hide(&mut self) {
        if self.clip.is_visible() {
            self.clip.set_visible(false);
        }
        self.visible = false;
    }
}

fn color_image(picture: &gdk::Texture) -> Option<egui::ColorImage> {
    let (width, height) = (
        usize::try_from(picture.width()).ok()?,
        usize::try_from(picture.height()).ok()?,
    );
    if width == 0 || height == 0 {
        return None;
    }
    let mut bytes = vec![0; width * height * 4];
    picture.download(&mut bytes, width * 4);
    // GDK returns premultiplied ARGB words in native byte order.
    let pixels = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| {
            let [a, r, g, b] = u32::from_ne_bytes(*word).to_be_bytes();
            Color32::from_rgba_premultiplied(r, g, b, a)
        })
        .collect();
    Some(egui::ColorImage::new([width, height], pixels))
}

impl Drop for Page {
    fn drop(&mut self) {
        self.clip.unparent();
    }
}

fn connect_input(
    view: &WebView,
    clip: &gtk4::Overlay,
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
    let scroll = crate::host::scroll_controller(&input.momentum, true, wake);
    scroll.set_propagation_phase(gtk4::PropagationPhase::Capture);
    scroll.connect_scroll(move |controller, _dx, dy| {
        if controller.unit() == gdk::ScrollUnit::Wheel {
            wheel.momentum.ease(dy as f32 * 48.);
        } else {
            wheel.momentum.stop();
            wheel.wheel.set(wheel.wheel.get() + dy as f32);
        }
        wake_for_scroll();
        glib::Propagation::Stop
    });
    // Capture on the parent before WebKit can start its own scroll gesture.
    clip.add_controller(scroll);

    let focus = view.clone();
    let click = gtk4::GestureClick::new();
    click.set_button(0);
    let pressed = input.clone();
    click.connect_pressed(move |_, _, _, _| {
        pressed.momentum.stop();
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
                input.momentum.ease(delta);
                wake_keys();
                // Stay in the message so the next Page Up or Page Down still scrolls it.
                return glib::Propagation::Stop;
            }
        }
        let Some(key) = name.as_deref().and_then(crate::host::egui_key) else {
            return glib::Propagation::Proceed;
        };
        input.momentum.stop();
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
    signals: &Rc<Signals>,
    ctx: &Context,
) -> Result<()> {
    let manager = view
        .user_content_manager()
        .context("WebKit content manager unavailable")?;
    let (page, page_layout, repaint) = (signals.clone(), layout.clone(), ctx.clone());
    manager.connect_script_message_received(Some("height"), move |_, value| {
        if let Some((generation, height)) = value.to_str().split_once(':')
            && generation.parse::<u32>() == Ok(page.generation.get())
            && let Ok(height) = height.parse::<f32>()
            && height.is_finite()
            && height > 0.
        {
            let height = height.clamp(16., 1_000_000.);
            if !matches!(page_layout.get(), Layout::Ready(old) if old == height) {
                page_layout.set(Layout::Ready(height));
                repaint.request_repaint();
            }
        }
    });
    let (page, repaint) = (signals.clone(), ctx.clone());
    manager.connect_script_message_received(Some("images"), move |_, value| {
        if let Some((generation, images)) = value.to_str().split_once(':')
            && generation.parse::<u32>() == Ok(page.generation.get())
        {
            page.wanted_images.borrow_mut().extend(
                images
                    .split(',')
                    .filter_map(|index| index.parse::<usize>().ok()),
            );
            repaint.request_repaint();
        }
    });
    for name in ["height", "images"] {
        ensure!(
            manager.register_script_message_handler(name, Some(WORLD)),
            "Could not set up HTML layout reporting"
        );
    }
    let (page, page_layout, repaint) = (signals.clone(), layout.clone(), ctx.clone());
    view.connect_load_changed(move |view, event| {
        // The blank page that starts WebKit early has nothing to measure.
        if event == LoadEvent::Finished && page.generation.get() != 0 {
            let (page, layout, repaint) = (page.clone(), page_layout.clone(), repaint.clone());
            let expected_generation = page.generation.get();
            let script = format!(
                "document.documentElement.setAttribute('data-tandem-scroll', '{}');\n({PAGE_SCRIPT})({});",
                page.scroll_top.get(),
                page.options.borrow(),
            );
            view.evaluate_javascript(
                &script,
                Some(WORLD),
                None,
                gtk4::gio::Cancellable::NONE,
                move |result| {
                    if let Err(error) = result
                        && page.generation.get() == expected_generation
                    {
                        eprintln!("HTML reader: {error}");
                        layout.set(Layout::Failed);
                        repaint.request_repaint();
                    }
                },
            );
        }
    });
    let (page, page_layout, repaint) = (signals.clone(), layout.clone(), ctx.clone());
    view.connect_web_process_terminated(move |_, reason| {
        eprintln!("HTML reader: WebKit terminated ({reason:?})");
        // Views share a process, so one bad message can stop its neighbors.
        // Reload each of them once before giving up.
        page.crashes.set(page.crashes.get() + 1);
        page_layout.set(if page.crashes.get() > 1 {
            Layout::Failed
        } else {
            Layout::Loading
        });
        repaint.request_repaint();
    });
    Ok(())
}

fn apply_colors(view: &WebView, body: &Body) {
    let background = if body.original_colors {
        Color32::WHITE
    } else {
        body.theme.surface
    };
    // A full-height wrapper would otherwise follow the size of the pane. Some
    // senders position their whole layout, so the body has to contain it.
    let mut css = format!(
        "html {{ overflow-y: hidden !important; scrollbar-width: none !important; scroll-behavior: auto !important;
                 height: auto !important; min-height: 0 !important; color-scheme: light !important;
                 background: #{:02x}{:02x}{:02x} !important; }}
         body {{ display: flow-root !important; position: relative !important; height: auto !important; min-height: 0 !important; }}
         * {{ transition: none !important; }}",
        background.r(),
        background.g(),
        background.b()
    );
    if body.document.prose {
        css.push_str("body { max-width: 750px !important; }");
        if !body.original_colors {
            css.push_str("body { margin: 0 !important; }");
        }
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

    fn inspect(page: &Page, script: &str) -> Result<serde_json::Value> {
        let value = Rc::new(RefCell::new(None));
        let result = value.clone();
        page.view.evaluate_javascript(
            &format!("JSON.stringify({script})"),
            Some(WORLD),
            None,
            gtk4::gio::Cancellable::NONE,
            move |value| *result.borrow_mut() = Some(value),
        );
        wait_until(|| value.borrow().is_some())?;
        Ok(serde_json::from_str(&value.take().unwrap()?.to_str())?)
    }

    // GTK belongs to one thread, so both checks share a test.
    #[test]
    #[ignore = "requires a Wayland session with WebKitGTK"]
    fn html_messages_scroll_and_adapt() -> Result<()> {
        gdk::set_allowed_backends("wayland");
        gtk4::init()?;
        let window = gtk4::Window::new();
        window.set_default_size(1000, 700);
        let overlay = gtk4::Overlay::new();
        window.set_child(Some(&overlay));
        window.present();
        let mut reader = Reader::new(&overlay, Rc::new(|| {}), Rc::new(|| {}), Rc::default());
        let ctx = Context::default();
        let mut view = reader.new_page(&ctx)?;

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
        view.show(&body, clip, false, &ctx);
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
        view.show(&body, clip, false, &ctx);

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
        view.show(&body, clip, false, &ctx);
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

        // The top or bottom edge moving through the pane must not resize the
        // page, and the document has to reach the offset egui asks for.
        let shape = "({ y: scrollY, viewport: innerHeight })";
        let full = inspect(&view, shape)?;
        for (top, y) in [(200., 0.), (150. - height, height - 300.)] {
            body.rect = Rect::from_min_size(egui::pos2(0., top), egui::vec2(450., height));
            view.show(&body, clip, false, &ctx);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let now = inspect(&view, shape)?;
                assert_eq!(
                    now["viewport"], full["viewport"],
                    "scrolling resized the page"
                );
                if (now["y"].as_f64().unwrap() - f64::from(y)).abs() < 1. {
                    break;
                }
                ensure!(Instant::now() < deadline, "wanted {y}, got {now}");
            }
        }
        body.rect = clip;

        // Some senders position the whole message, which leaves the body empty.
        let raw = "Content-Type: text/html\r\n\r\n<body style='margin:0'><div style='position:absolute;top:0;bottom:20px'><p style='height:900px;margin:0'>Trip</p></div></body>";
        body.id.1 = "positioned".into();
        body.document = Arc::new(crate::html_mail::from_mime(raw.as_bytes(), |_| None).unwrap());
        view.show(&body, clip, false, &ctx);
        wait_until(|| matches!(view.layout.get(), Layout::Ready(_)))?;
        assert!(matches!(view.layout.get(), Layout::Ready(height) if height == 900.));

        let raw = r##"Content-Type: text/html

<body bgcolor="#f4f4f7"><div style="display:none;color:#fff">x</div>
<table align="center" width="400" bgcolor="#ffffff"><tr><td>
<p id="text" style="color:#222;transition:color 9s">Text</p><p id="blank" style="color:#fff">Preheader</p>
<a id="button" href="https://example.org/" style="background:#e4572e;color:#fff">Open</a>
<img id="spacer" width="400" height="2" src="data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7">
<img id="late" src="https://example.org/logo.png" alt="Logo">
<div id="hero" style="background-image:url(https://example.org/hero.png)">Hero</div>
</td></tr></table></body>"##;
        body.id.1 = "designed".into();
        body.document = Arc::new(crate::html_mail::from_mime(raw.as_bytes(), |_| None).unwrap());
        view.show(&body, clip, false, &ctx);
        wait_until(|| matches!(view.layout.get(), Layout::Ready(_)))?;
        let look = inspect(
            &view,
            r#"(() => {
                const style = (id) => getComputedStyle(document.getElementById(id));
                return {
                    page: getComputedStyle(document.body).backgroundColor,
                    card: getComputedStyle(document.querySelector("table")).backgroundColor,
                    text: style("text").color, blank: style("blank").color,
                    button: [style("button").backgroundColor, style("button").color],
                    spacer: document.getElementById("spacer").offsetHeight,
                };
            })()"#,
        )?;
        assert_eq!(look["page"], "rgba(0, 0, 0, 0)");
        assert_eq!(look["card"], "rgb(40, 40, 40)");
        assert_eq!(look["text"], "rgb(235, 219, 178)");
        assert_eq!(look["blank"], look["card"], "hidden text became visible");
        assert_eq!(
            look["button"],
            serde_json::json!(["rgb(228, 87, 46)", "rgb(255, 255, 255)"])
        );
        assert_eq!(look["spacer"], 2);

        // The page asks for the background it uses. Late images join it in place.
        wait_until(|| !view.signals.wanted_images.borrow().is_empty())?;
        view.show(&body, clip, false, &ctx);
        assert_eq!(body.document.wanted_images().len(), 2);
        let generation = view.signals.generation.get();
        let mut logo = std::io::Cursor::new(Vec::new());
        black_logo().write_to(&mut logo, image::ImageFormat::Png)?;
        for (index, _) in body.document.wanted_images() {
            body.document.add_image(index, logo.get_ref());
        }
        view.show(&body, clip, false, &ctx);
        let late = r#"[document.getElementById("late").naturalWidth,
            document.getElementById("late").style.filter,
            getComputedStyle(document.getElementById("hero")).backgroundImage.slice(0, 20)]"#;
        let expected = serde_json::json!([60, "invert(1)", "url(\"data:image/png;"]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while inspect(&view, late)? != expected {
            ensure!(Instant::now() < deadline, "{}", inspect(&view, late)?);
        }
        assert_eq!(view.signals.generation.get(), generation, "page reloaded");
        Ok(())
    }

    // Black artwork on a transparent background.
    fn black_logo() -> image::RgbaImage {
        image::RgbaImage::from_fn(60, 60, |x, _| {
            image::Rgba([0, 0, 0, if x < 30 { 255 } else { 0 }])
        })
    }
}
