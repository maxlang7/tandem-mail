use std::{
    collections::BTreeSet,
    process::Stdio,
    sync::{Arc, Mutex as SyncMutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use html5ever::{parse_document, tendril::TendrilSink};
use mail_parser::{MessageParser, MimeHeaders, PartType};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex, Semaphore, mpsc, oneshot},
};

use crate::message_body::{self, IMAGE_LIMIT, ImageSource};

pub mod benchmark;
mod raster_cache;
pub use raster_cache::render_cached;

const MAX_IMAGES: usize = 24 * 1024 * 1024;
const TILE_HEIGHT: u32 = 1536;
static RENDERER: Semaphore = Semaphore::const_new(1);
const IDLE_TIMEOUT: Duration = Duration::from_secs(15);
static WORKER: Mutex<Option<mpsc::Sender<RenderJob>>> = Mutex::const_new(None);

struct RenderJob {
    document: Document,
    width: u32,
    density: u32,
    reply: oneshot::Sender<Result<Page>>,
}

// Gmail's own defaults. Most mail is tested against them, so they give the
// closest match for messages that leave the font or line height unset.
const HEAD: &str = "<!doctype html><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\"><style>html{color-scheme:light}body{font:14px/1.5 Arial,Helvetica,sans-serif;overflow-wrap:break-word}img{max-width:calc(100vw - 16px)}img:not([src]){visibility:hidden!important}img[data-tandem-failed]:not([src]):not([alt=\"\"]){visibility:visible!important;opacity:.6}</style>";
// Marks a CSS image that is not downloaded yet. The reader finds it in the
// computed style and asks for it, so unused print or phone images stay unfetched.
pub(crate) const CSS_IMAGE: &str = "data:,tandem-";

pub struct Document {
    pub(crate) html: String,
    animated: Vec<Arc<[u8]>>,
    pub missing: BTreeSet<Url>,
    /// Personal mail has no layout of its own and reads best in a narrow column.
    pub(crate) prose: bool,
    remote: Vec<Url>,
    images: SyncMutex<LateImages>,
    quoted: usize,
}

// Images that arrive after the document was built. The reader adds them to the
// open page, which keeps its scroll position and selection.
#[derive(Default)]
struct LateImages {
    wanted: BTreeSet<usize>,
    loaded: Vec<(usize, Arc<str>)>,
    bytes: usize,
}

impl Document {
    fn new() -> Self {
        Self {
            html: HEAD.to_owned(),
            animated: Vec::new(),
            missing: BTreeSet::new(),
            prose: true,
            remote: Vec::new(),
            images: SyncMutex::default(),
            quoted: 0,
        }
    }

    pub(crate) fn want_image(&self, index: usize) {
        if index < self.remote.len() {
            let mut images = self.images.lock().unwrap();
            if !images
                .loaded
                .iter()
                .any(|(loaded, uri)| *loaded == index && !uri.is_empty())
            {
                images.wanted.insert(index);
            }
        }
    }

    pub fn wanted_images(&self) -> Vec<(usize, Url)> {
        let images = self.images.lock().unwrap();
        images
            .wanted
            .iter()
            .map(|index| (*index, self.remote[*index].clone()))
            .collect()
    }

    pub fn add_image(&self, index: usize, bytes: &[u8]) {
        let mut images = self.images.lock().unwrap();
        images.wanted.remove(&index);
        if images.bytes + bytes.len() <= MAX_IMAGES
            && let Some(uri) = data_uri(bytes)
        {
            images.bytes += uri.len();
            images.loaded.push((index, uri.into()));
        }
    }

    /// An empty address tells the page to show the caption instead.
    pub fn fail_image(&self, index: usize) {
        let mut images = self.images.lock().unwrap();
        images.loaded.push((index, "".into()));
    }

    pub(crate) fn images_after(&self, count: usize) -> Vec<(usize, Arc<str>)> {
        let images = self.images.lock().unwrap();
        images.loaded.get(count..).unwrap_or_default().to_vec()
    }

    pub fn bytes(&self) -> usize {
        self.html.len() + self.images.lock().unwrap().bytes
    }

    fn remote_index(&mut self, url: Url) -> usize {
        self.remote
            .iter()
            .position(|known| *known == url)
            .unwrap_or_else(|| {
                self.remote.push(url);
                self.remote.len() - 1
            })
    }
}

pub fn from_mime(raw: &[u8], cached_image: impl Fn(&Url) -> Option<Vec<u8>>) -> Option<Document> {
    let message = MessageParser::default().parse(raw)?;
    message.html_bodies().find_map(message_body::html_part)?;
    let mut document = Document::new();
    let mut remaining = MAX_IMAGES;
    let embedded = |id: &str| {
        let part = message
            .parts
            .iter()
            .find(|part| part.content_id() == Some(id))?;
        let bytes = part.contents();
        (part.is_binary() && bytes.len() <= IMAGE_LIMIT).then(|| Arc::from(bytes))
    };
    // Apple Mail splits the text around an attachment, and mailing lists append
    // a plain footer. All of those parts belong to the message.
    for part in message.html_bodies() {
        if let Some(html) = message_body::html_part(part) {
            let dom: RcDom = parse_document(RcDom::default(), Default::default()).one(html);
            for child in dom.document.children.borrow().iter() {
                write_node(
                    child,
                    &mut document,
                    &embedded,
                    &cached_image,
                    &mut remaining,
                    0,
                );
            }
        } else if let PartType::Text(text) = &part.body
            && !text.trim().is_empty()
        {
            document
                .html
                .push_str("<div style=\"white-space:pre-wrap;overflow-wrap:anywhere\">");
            escape(&mut document.html, text.trim_end());
            document.html.push_str("</div>");
        }
    }
    Some(document)
}

fn write_node(
    node: &Handle,
    document: &mut Document,
    embedded: &dyn Fn(&str) -> Option<Arc<[u8]>>,
    cached: &impl Fn(&Url) -> Option<Vec<u8>>,
    remaining: &mut usize,
    depth: usize,
) {
    if depth >= 128 {
        return;
    }
    match &node.data {
        NodeData::Text { contents } => escape(&mut document.html, &contents.borrow()),
        NodeData::Element { name, attrs, .. } => {
            let tag = name.local.as_ref();
            if name.ns.as_ref() != "http://www.w3.org/1999/xhtml"
                || matches!(
                    tag,
                    "script"
                        | "noscript"
                        | "template"
                        | "plaintext"
                        | "xmp"
                        | "noembed"
                        | "meta"
                        | "base"
                        | "link"
                        | "iframe"
                        | "frame"
                        | "frameset"
                        | "object"
                        | "embed"
                        | "input"
                        | "button"
                        | "select"
                        | "textarea"
                        | "audio"
                        | "video"
                        | "canvas"
                        | "portal"
                        | "title"
                )
            {
                return;
            }
            if tag == "style" {
                let text: String = node
                    .children
                    .borrow()
                    .iter()
                    .filter_map(|child| match &child.data {
                        NodeData::Text { contents } => Some(contents.borrow().to_string()),
                        _ => None,
                    })
                    .collect();
                // Outlook wraps its rules in an HTML comment, which CSS ignores.
                // Only a closing tag could end the element early.
                if !text.to_ascii_lowercase().contains("</style") {
                    document.note_css(&text);
                    let css = write_css(&text, document, embedded, cached, remaining);
                    document.html.push_str("<style>");
                    document.html.push_str(&css);
                    document.html.push_str("</style>");
                }
                return;
            }
            let attrs = attrs.borrow();
            let attr = |key| {
                attrs
                    .iter()
                    .find(|attr| attr.name.ns.is_empty() && attr.name.local.as_ref() == key)
                    .map(|attr| attr.value.as_ref())
            };
            if tag == "img"
                && message_body::tracking_pixel(
                    attr("style").unwrap_or_default(),
                    attr("width"),
                    attr("height"),
                    attr("src"),
                )
            {
                return;
            }
            if tag == "center"
                || attr("align").is_some_and(|align| align.eq_ignore_ascii_case("center"))
            {
                document.note_layout();
            }
            let emitted = !matches!(tag, "html" | "head" | "form" | "picture");
            if emitted {
                document.html.push('<');
                document.html.push_str(tag);
                for attr in attrs.iter().filter(|attr| attr.name.ns.is_empty()) {
                    let key = attr.name.local.as_ref();
                    if matches!(
                        key,
                        "class"
                            | "id"
                            | "align"
                            | "valign"
                            | "width"
                            | "height"
                            | "cellpadding"
                            | "cellspacing"
                            | "colspan"
                            | "rowspan"
                            | "span"
                            | "border"
                            | "bgcolor"
                            | "color"
                            | "size"
                            | "face"
                            | "alt"
                            | "title"
                            | "hidden"
                            | "dir"
                            | "lang"
                            | "role"
                            | "start"
                            | "type"
                            | "reversed"
                            | "nowrap"
                            | "hspace"
                            | "vspace"
                    ) {
                        write_attr(&mut document.html, key, &attr.value);
                    }
                }
                // The attribute form of a background loses to CSS, so it goes first.
                let mut css = String::new();
                if let Some(raw) = attr("background") {
                    css.push_str(&format!(
                        "background-image:url({});",
                        raw.trim().replace(['(', ')', '"', '\'', ';', ' '], "")
                    ));
                }
                css.push_str(attr("style").unwrap_or_default());
                if !css.is_empty() {
                    document.note_css(&css);
                    let css = write_css(&css, document, embedded, cached, remaining);
                    write_attr(&mut document.html, "style", &css);
                }
                if tag == "a"
                    && let Some(link) = attr("href").and_then(message_body::web_url)
                {
                    write_attr(&mut document.html, "href", link.as_str());
                }
                if tag == "img"
                    && let Some(source) =
                        attr("src").and_then(|raw| message_body::image_source(raw, embedded))
                {
                    if source.is_shared_emoji()
                        && attr("width").is_none()
                        && attr("height").is_none()
                    {
                        write_attr(&mut document.html, "width", "18");
                    }
                    write_image(document, source, cached, remaining);
                }
                document.html.push('>');
            }
            if !matches!(tag, "area" | "br" | "col" | "hr" | "img" | "source" | "wbr") {
                document.quoted += usize::from(tag == "blockquote");
                for child in node.children.borrow().iter() {
                    write_node(child, document, embedded, cached, remaining, depth + 1);
                }
                document.quoted -= usize::from(tag == "blockquote");
                if emitted {
                    document.html.push_str("</");
                    document.html.push_str(tag);
                    document.html.push('>');
                }
            }
        }
        _ => {}
    }
}

impl Document {
    fn note_layout(&mut self) {
        // A newsletter quoted in a reply does not make the reply a newsletter.
        self.prose &= self.quoted > 0;
    }

    fn note_css(&mut self, css: &str) {
        if self.prose && self.quoted == 0 {
            let css = css.to_ascii_lowercase();
            let centered = css.split([';', '{', '}']).any(|rule| {
                rule.split_once(':').is_some_and(|(key, value)| {
                    (key.trim().starts_with("margin") && value.contains("auto"))
                        || (key.trim() == "text-align" && value.contains("center"))
                })
            });
            if centered {
                self.note_layout();
            }
        }
    }
}

// Adjusts sender CSS for the reader. The reader adapts light colors itself, so
// it must not also receive a sender's partial dark mode when the desktop is dark.
fn write_css(
    css: &str,
    document: &mut Document,
    embedded: &dyn Fn(&str) -> Option<Arc<[u8]>>,
    cached: &impl Fn(&Url) -> Option<Vec<u8>>,
    remaining: &mut usize,
) -> String {
    let lower = css.to_ascii_lowercase();
    let mut output = String::with_capacity(css.len());
    let mut done = 0;
    let mut at = 0;
    while let Some(next) = lower[at..].find(['u', 'p']).map(|found| found + at) {
        at = next + 1;
        if lower[next..].starts_with("prefers-color-scheme") {
            let Some(end) = lower[next..].find(')').map(|end| end + next) else {
                break;
            };
            output.push_str(&css[done..next]);
            // Always true for light, always false for dark.
            output.push_str(if lower[next..end].contains("dark") {
                "max-width:0"
            } else {
                "min-width:0"
            });
            (done, at) = (end, end);
        } else if lower[next..].starts_with("url(") {
            let start = next + 4;
            let Some(end) = lower[start..].find(')').map(|end| end + start) else {
                break;
            };
            at = end;
            let declaration = lower[..next].rfind(['{', '}', ';']).map_or(0, |i| i + 1);
            if !lower[declaration..next]
                .trim_start()
                .starts_with("background")
            {
                continue;
            }
            let raw = css[start..end].trim().trim_matches(['"', '\'']);
            let Some(source) = message_body::image_source(raw, embedded) else {
                continue;
            };
            output.push_str(&css[done..start]);
            let bytes = match source {
                ImageSource::Local(bytes) => Some(bytes),
                ImageSource::Remote(url) => {
                    let bytes = cached(&url).map(Arc::from);
                    if bytes.is_none() {
                        let index = document.remote_index(url);
                        output.push_str(&format!("{CSS_IMAGE}{index}"));
                    }
                    bytes
                }
            };
            if let Some(bytes) = bytes
                && let Some(uri) = take_budget(&bytes, remaining)
            {
                output.push_str(&uri);
            }
            done = end;
        }
    }
    output.push_str(&css[done..]);
    output
}

fn data_uri(bytes: &[u8]) -> Option<String> {
    let kind = match image::guess_format(bytes) {
        Ok(image::ImageFormat::Gif) => "gif",
        Ok(image::ImageFormat::Jpeg) => "jpeg",
        Ok(image::ImageFormat::Png) => "png",
        Ok(image::ImageFormat::WebP) => "webp",
        _ => return None,
    };
    let mut uri = format!("data:image/{kind};base64,");
    STANDARD.encode_string(bytes, &mut uri);
    Some(uri)
}

fn take_budget(bytes: &[u8], remaining: &mut usize) -> Option<String> {
    if bytes.len() > IMAGE_LIMIT || bytes.len() > *remaining {
        return None;
    }
    let uri = data_uri(bytes)?;
    *remaining -= bytes.len();
    Some(uri)
}

fn write_image(
    document: &mut Document,
    source: ImageSource,
    cached: &impl Fn(&Url) -> Option<Vec<u8>>,
    remaining: &mut usize,
) {
    let bytes: Arc<[u8]> = match source {
        ImageSource::Local(bytes) => bytes,
        ImageSource::Remote(url) => match cached(&url) {
            Some(bytes) => bytes.into(),
            None => {
                let index = document.remote_index(url.clone());
                document.missing.insert(url);
                document.want_image(index);
                write_attr(&mut document.html, "data-tandem-image", &index.to_string());
                return;
            }
        },
    };
    let Some(uri) = take_budget(&bytes, remaining) else {
        return;
    };
    let gif = uri.starts_with("data:image/gif");
    document.html.push_str(" src=\"");
    document.html.push_str(&uri);
    document.html.push('"');
    if gif && document.animated.len() < 8 {
        write_attr(
            &mut document.html,
            "data-tandem-gif",
            &document.animated.len().to_string(),
        );
        document.animated.push(bytes);
    }
}

fn write_attr(output: &mut String, key: &str, value: &str) {
    output.push(' ');
    output.push_str(key);
    output.push_str("=\"");
    escape(output, value);
    output.push('"');
}

fn escape(output: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            _ => output.push(c),
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct Bounds {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Link {
    pub url: String,
    pub bounds: Bounds,
}

#[derive(Clone, Deserialize, Serialize)]
struct GifBounds {
    index: usize,
    bounds: Bounds,
}

#[derive(Clone, Deserialize, Serialize)]
struct Layout {
    height: u32,
    links: Vec<Link>,
    gifs: Vec<GifBounds>,
}

pub struct Page {
    pub width: u32,
    pub height: u32,
    pub density: u32,
    pub tiles: Vec<image::RgbaImage>,
    pub links: Vec<Link>,
    pub animated: Vec<(Bounds, Arc<[u8]>)>,
    pub missing: BTreeSet<Url>,
    snapshot: Option<Snapshot>,
}

#[derive(Deserialize, Serialize)]
struct SnapshotSize {
    width: u32,
    density: u32,
    layout: Layout,
}

struct Snapshot {
    size: SnapshotSize,
    png: Vec<u8>,
}

impl Snapshot {
    async fn decode(self, document: Document) -> Result<Page> {
        let (snapshot, tiles) = tokio::task::spawn_blocking(move || -> Result<_> {
            let SnapshotSize {
                width,
                density,
                ref layout,
            } = self.size;
            ensure!(
                (1..=1800).contains(&width)
                    && (1..=2).contains(&density)
                    && (1..=8200).contains(&layout.height),
                "Invalid cached viewport"
            );
            let mut reader = image::ImageReader::with_format(
                std::io::Cursor::new(&self.png),
                image::ImageFormat::Png,
            );
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(width * density);
            limits.max_image_height = Some(layout.height * density);
            limits.max_alloc = Some(128 * 1024 * 1024);
            reader.limits(limits);
            let pixels = reader.decode()?.into_rgba8();
            ensure!(
                pixels.width() == width * density && pixels.height() == layout.height * density,
                "Unexpected HTML capture size"
            );
            let tile_height = TILE_HEIGHT * density;
            let tiles = if pixels.height() <= tile_height {
                vec![pixels]
            } else {
                pixels
                    .as_raw()
                    .chunks((pixels.width() * tile_height * 4) as usize)
                    .map(|bytes| {
                        image::RgbaImage::from_raw(
                            pixels.width(),
                            bytes.len() as u32 / (pixels.width() * 4),
                            bytes.to_vec(),
                        )
                        .unwrap()
                    })
                    .collect()
            };
            Ok((self, tiles))
        })
        .await??;
        Ok(Page {
            width: snapshot.size.width,
            height: snapshot.size.layout.height,
            density: snapshot.size.density,
            tiles,
            links: snapshot.size.layout.links.clone(),
            animated: snapshot
                .size
                .layout
                .gifs
                .iter()
                .filter_map(|gif| Some((gif.bounds, document.animated.get(gif.index)?.clone())))
                .collect(),
            missing: document.missing,
            snapshot: Some(snapshot),
        })
    }
}

pub async fn render(document: Document, width: u32, density: u32) -> Result<Page> {
    ensure!(
        (1..=1800).contains(&width) && (1..=2).contains(&density),
        "Unsupported HTML viewport"
    );
    let _permit = RENDERER.acquire().await?;
    let (reply, result) = oneshot::channel();
    let mut job = RenderJob {
        document,
        width,
        density,
        reply,
    };
    loop {
        let sender = {
            let mut worker = WORKER.lock().await;
            if worker.as_ref().is_none_or(mpsc::Sender::is_closed) {
                let (send, receive) = mpsc::channel(1);
                *worker = Some(send);
                tokio::spawn(render_worker(receive));
            }
            worker.as_ref().unwrap().clone()
        };
        match sender.send(job).await {
            Ok(()) => break,
            // The idle deadline can expire between cloning and sending.
            Err(error) => job = error.0,
        }
    }
    result.await.context("The HTML renderer stopped")?
}

async fn render_worker(mut jobs: mpsc::Receiver<RenderJob>) {
    let mut browser: Option<Brave> = None;
    while let Ok(Some(mut job)) = tokio::time::timeout(IDLE_TIMEOUT, jobs.recv()).await {
        if job.reply.is_closed() {
            continue;
        }
        if browser.is_none() {
            match Brave::start() {
                Ok(brave) => browser = Some(brave),
                Err(error) => {
                    let _ = job.reply.send(Err(error));
                    continue;
                }
            }
        }
        let brave = browser.as_mut().unwrap();
        let result = tokio::select! {
            biased;
            // A canceled preload must not hold up the message the user clicked.
            _ = job.reply.closed() => { browser = None; continue; }
            result = tokio::time::timeout(Duration::from_secs(12), brave.render(job.document, job.width, job.density)) => {
                result.context("The HTML renderer timed out").and_then(|result| result)
            }
        };
        // Never reuse a partially completed CDP conversation after a failure.
        if result.is_err() {
            browser = None;
        }
        let _ = job.reply.send(result);
    }
    if let Some(mut brave) = browser {
        let _ = brave.child.kill().await;
    }
}

// DevTools drives the isolated browser over private file descriptors. The mail
// document has no access to the pipe, and this worker never navigates to a mail link.
struct Brave {
    child: Child,
    to_browser: ChildStdin,
    from_browser: BufReader<ChildStdout>,
    serial: u32,
    session: Option<String>,
    frame: Option<String>,
    viewport: Option<(u32, u32)>,
    _profile: tempfile::TempDir,
}

impl Brave {
    fn start() -> Result<Self> {
        let profile = tempfile::Builder::new().prefix("tandem-html-").tempdir()?;
        let mut child = Command::new("sh")
            .args([
                "-c",
                "exec 3<&0 4>&1; exec </dev/null >/dev/null; if command -v brave >/dev/null; then exec brave \"$@\"; fi; exec brave-browser \"$@\"",
                "tandem-html",
                "--headless",
                "--no-startup-window",
                "--disable-gpu",
                "--remote-debugging-pipe",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                "--host-resolver-rules=MAP * ~NOTFOUND",
            ])
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Could not start Brave for HTML mail")?;
        let to_browser = child.stdin.take().context("Missing Brave input pipe")?;
        let from_browser =
            BufReader::new(child.stdout.take().context("Missing Brave output pipe")?);
        Ok(Self {
            child,
            to_browser,
            from_browser,
            serial: 0,
            session: None,
            frame: None,
            viewport: None,
            _profile: profile,
        })
    }

    async fn call(&mut self, name: &str, params: Value) -> Result<Value> {
        self.serial += 1;
        let mut request = json!({"id":self.serial,"method":name,"params":params});
        if let Some(session) = &self.session {
            request["sessionId"] = json!(session);
        }
        let mut request = serde_json::to_vec(&request)?;
        request.push(0);
        self.to_browser.write_all(&request).await?;
        let mut response = Vec::new();
        loop {
            response.clear();
            ensure!(
                self.from_browser.read_until(0, &mut response).await? > 0,
                "Brave closed the renderer"
            );
            ensure!(response.pop() == Some(0), "Incomplete renderer response");
            let value: Value = serde_json::from_slice(&response)?;
            if value["id"].as_u64() == Some(self.serial.into()) {
                if let Some(error) = value.get("error") {
                    bail!("{name}: {}", error["message"]);
                }
                return Ok(value["result"].clone());
            }
        }
    }

    async fn set_viewport(&mut self, width: u32, density: u32) -> Result<()> {
        if self.viewport == Some((width, density)) {
            return Ok(());
        }
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({"width":width,"height":720,"deviceScaleFactor":density,"mobile":false}),
        )
        .await?;
        self.viewport = Some((width, density));
        Ok(())
    }

    async fn initialize(&mut self) -> Result<()> {
        if self.session.is_some() {
            return Ok(());
        }
        let target = self
            .call("Target.createTarget", json!({"url":"about:blank"}))
            .await?;
        let attach = self
            .call(
                "Target.attachToTarget",
                json!({"targetId": target["targetId"],"flatten": true}),
            )
            .await?;
        self.session = Some(
            attach["sessionId"]
                .as_str()
                .context("Missing Brave session")?
                .to_owned(),
        );
        let frame = self.call("Page.getFrameTree", json!({})).await?;
        self.frame = Some(
            frame["frameTree"]["frame"]["id"]
                .as_str()
                .context("Missing HTML frame")?
                .to_owned(),
        );
        self.call("Network.enable", json!({})).await?;
        self.call(
            "Network.setBlockedURLs",
            json!({"urls":["http://*","https://*","file://*","ftp://*"]}),
        )
        .await?;
        self.call("Emulation.setScrollbarsHidden", json!({"hidden":true}))
            .await?;
        Ok(())
    }

    async fn render(&mut self, document: Document, width: u32, mut density: u32) -> Result<Page> {
        self.initialize().await?;
        self.call("Page.setWebLifecycleState", json!({"state":"active"}))
            .await?;
        self.set_viewport(width, density).await?;
        self.call(
            "Page.setDocumentContent",
            json!({"frameId":self.frame, "html":document.html}),
        )
        .await?;
        let result = self
            .call(
                "Runtime.evaluate",
                json!({"expression":MEASURE_PAGE, "awaitPromise":true, "returnByValue":true}),
            )
            .await?;
        let layout: Layout = serde_json::from_value(result["result"]["value"].clone())
            .context("Could not measure HTML mail")?;
        ensure!(
            (1..=8200).contains(&layout.height),
            "HTML mail is too tall for the inline reader"
        );
        if width * layout.height * density.pow(2) > 16_000_000 {
            density = 1;
            self.set_viewport(width, density).await?;
        }
        // One compositor capture avoids waiting for a new frame for each tile.
        // Fast PNG encoding is lossless; texture tiling happens after decoding.
        let capture = self
            .call(
                "Page.captureScreenshot",
                json!({
                    "format":"png", "optimizeForSpeed":true, "captureBeyondViewport":true,
                    "clip":{"x":0,"y":0,"width":width,"height":layout.height,"scale":1}
                }),
            )
            .await?;
        self.call("Page.setWebLifecycleState", json!({"state":"frozen"}))
            .await?;
        let png = STANDARD.decode(
            capture["data"]
                .as_str()
                .context("Missing rendered HTML image")?,
        )?;
        Snapshot {
            size: SnapshotSize {
                width,
                density,
                layout,
            },
            png,
        }
        .decode(document)
        .await
    }
}

const MEASURE_PAGE: &str = r#"
(async () => {
    await Promise.all(Array.from(document.images, image => image.decode().catch(() => {})));
    const visible = node => {
        const style = getComputedStyle(node);
        return style.visibility === 'visible' && Number(style.opacity) > 0;
    };
    const shape = ({x, y, width, height}) => ({x, y, width, height});
    const hasArea = ({x, y, width, height}) => width > 0 && height > 0 && x + width > 0 && y + height > 0;
    const links = Array.from(document.querySelectorAll('a[href]'))
        .filter(visible)
        .flatMap(a => Array.from(a.getClientRects(), shape)
            .filter(hasArea).map(bounds => ({url:a.getAttribute('href'), bounds})));
    const gifs = Array.from(document.querySelectorAll('img[data-tandem-gif]'))
        .filter(image => image.naturalWidth > 0 && visible(image))
        .map(image => {
            const bounds = shape(image.getBoundingClientRect());
            image.style.setProperty('visibility', 'hidden', 'important');
            return {index:Number(image.dataset.tandemGif), bounds};
        }).filter(gif => hasArea(gif.bounds));
    const body = document.body;
    const root = document.documentElement;
    const height = Math.ceil(Math.max(1, body.getBoundingClientRect().bottom, body.scrollHeight,
        root.scrollHeight > innerHeight ? root.scrollHeight : 0));
    return {height, links:links.slice(0, 2000), gifs};
})()
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_html() -> &'static [u8] {
        br#"Content-Type: text/html; charset=utf-8

<html><head><meta http-equiv="refresh" content="0;url=https://example.org/"></head>
<body style="margin:0;background:#f2f2f2">
<table align="center" style="width:600px;background:#50288c"><tr><td>
<a href="https://example.org/thread" style="color:white">Open in Ed</a>
</td></tr></table>
<table align="center" width="600"><tr><td>
<img src="https://example.org/banner.png" style="height:14px;display:block" srcset="https://example.org/track.png" onerror="steal()">
</td><td width="100%">Account</td></tr></table>
<img src="https://example.org/tracking-pixel.gif" width="1" height="1" alt="tracking-pixel">
<img src="https://tartanconnect.cmu.edu/read/00000000-0000-0000-0000-000000000001.png" alt="read-receipt">
<script>steal()</script><iframe src="https://example.org/frame"></iframe>
<a href="javascript:steal()">Text</a>
</body></html>"#
    }

    #[test]
    fn preserves_mail_css_and_only_inlines_images_from_the_cache() {
        let page = from_mime(sample_html(), |_| None).unwrap();
        assert!(page.html.contains("width:600px;background:#50288c"));
        assert!(page.html.contains("https://example.org/thread"));
        assert!(page.html.contains("default-src 'none'"));
        assert_eq!(
            page.missing,
            BTreeSet::from([Url::parse("https://example.org/banner.png").unwrap()])
        );
        for filtered in [
            "steal",
            "srcset",
            "iframe",
            "http-equiv=\"refresh\"",
            "https://example.org/banner.png",
            "tracking-pixel",
            "read-receipt",
        ] {
            assert!(
                !page.html.contains(filtered),
                "{filtered} survived sanitization"
            );
        }
    }

    fn read(html: &str) -> Document {
        let raw = format!("Content-Type: text/html; charset=utf-8\r\n\r\n{html}");
        from_mime(raw.as_bytes(), |_| None).unwrap()
    }

    fn png() -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(4, 4, image::Rgba([9, 9, 9, 255]))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn keeps_outlook_rules_and_ignores_the_senders_dark_mode() {
        let page = read(
            "<style><!-- p.MsoNormal {margin:0in} --></style>
             <style>@media (prefers-color-scheme: dark) {p {color:red}}
                    @media screen and (PREFERS-COLOR-SCHEME:light) {p {color:blue}}</style><p>Hi</p>",
        );
        assert!(page.html.contains("p.MsoNormal {margin:0in}"));
        assert!(page.html.contains("@media (max-width:0) {p {color:red}}"));
        assert!(
            page.html
                .contains("@media screen and (min-width:0) {p {color:blue}}")
        );
    }

    #[test]
    fn css_images_wait_for_the_page_to_use_them() {
        let html = r#"<style>@font-face {src: url(https://example.org/font.woff)}
            @media print {#t {background-image: url('https://example.org/printed.gif')}}</style>
            <table background="https://example.org/tile.png"><tr>
            <td style="background: #123 url(https://example.org/hero.png) center">Hi</td></tr></table>"#;
        let page = read(html);
        // A print rule can report that the message was printed. Only images
        // that the open page actually shows may be requested.
        assert!(page.wanted_images().is_empty());
        for (index, name) in ["printed.gif", "tile.png", "hero.png"].iter().enumerate() {
            assert!(page.html.contains(&format!("{CSS_IMAGE}{index}")), "{name}");
            assert!(page.remote[index].path().ends_with(name));
        }
        page.want_image(2);
        page.want_image(99);
        assert_eq!(page.wanted_images().len(), 1);
        page.add_image(2, &png());
        assert!(page.wanted_images().is_empty());
        assert!(
            page.images_after(0)[0]
                .1
                .starts_with("data:image/png;base64,")
        );

        let raw = format!("Content-Type: text/html\r\n\r\n{html}");
        let page = from_mime(raw.as_bytes(), |url| {
            url.path().ends_with("hero.png").then(png)
        })
        .unwrap();
        assert!(
            page.html
                .contains("background: #123 url(data:image/png;base64,")
        );
    }

    #[test]
    fn failed_images_can_be_retried() {
        let page = read(r#"<img src="https://example.org/a.png" alt="Chart">"#);
        page.fail_image(0);
        assert_eq!(&*page.images_after(0)[0].1, "");
        assert_eq!(page.wanted_images().len(), 1);
        page.add_image(0, &png());
        assert_eq!(page.images_after(1).len(), 1);
        assert!(page.wanted_images().is_empty());
    }

    #[test]
    fn shows_every_part_of_a_message_split_around_an_attachment() {
        let raw = concat!(
            "Content-Type: multipart/mixed; boundary=b\r\n\r\n",
            "--b\r\nContent-Type: text/html\r\n\r\n<p>Before</p>\r\n",
            "--b\r\nContent-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename=a.pdf\r\n\r\nPDF\r\n",
            "--b\r\nContent-Type: text/html\r\n\r\n<p>After</p>\r\n",
            "--b\r\nContent-Type: text/plain\r\n\r\nList <footer>\r\n--b--\r\n",
        );
        let page = from_mime(raw.as_bytes(), |_| None).unwrap();
        for text in ["Before", "After", "List &lt;footer&gt;"] {
            assert!(page.html.contains(text), "{text}");
        }
        assert!(!page.html.contains("PDF"));
    }

    #[test]
    fn only_messages_without_their_own_layout_get_a_reading_column() {
        assert!(read("<div>Hi</div><blockquote><center>Ad</center></blockquote>").prose);
        assert!(read("<p style='margin:0 0 1em'>Hi</p>").prose);
        assert!(!read("<style>.card {margin: 0 auto}</style><div class=card>Hi</div>").prose);
        assert!(!read("<table align=center><tr><td>Hi</td></tr></table>").prose);
    }

    #[tokio::test]
    #[ignore = "requires the local Brave browser"]
    async fn renders_centered_css_table_with_clickable_link_geometry() -> Result<()> {
        let logo_color = image::Rgba([235, 31, 173, 255]);
        let logo = image::RgbaImage::from_pixel(40, 20, logo_color);
        let mut encoded = std::io::Cursor::new(Vec::new());
        logo.write_to(&mut encoded, image::ImageFormat::Png)?;
        let document = from_mime(sample_html(), |_| Some(encoded.get_ref().clone())).unwrap();
        let page = render(document, 1000, 2).await?;
        let image = &page.tiles[0];
        assert_eq!(image.width(), 2000);
        assert_eq!(image.get_pixel(50, 16).0, [242, 242, 242, 255]);
        assert_eq!(image.get_pixel(1500, 16).0, [80, 40, 140, 255]);
        assert_eq!(page.links.len(), 1);
        assert_eq!(page.links[0].url, "https://example.org/thread");
        assert!((200. ..215.).contains(&page.links[0].bounds.x));
        assert!(
            image.pixels().any(|pixel| *pixel == logo_color),
            "The table squeezed the logo out of view"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the local Brave browser"]
    async fn reused_page_replaces_content_and_matches_tiled_capture() -> Result<()> {
        let mut brave = Brave::start()?;
        let first = from_mime(sample_html(), |_| None).unwrap();
        brave.render(first, 1000, 2).await?;
        let session = brave.session.clone();
        let raw = b"Content-Type: text/html\r\n\r\n<body style=\"margin:0;background:#1b764e\"><a href=\"https://example.org/new\">New document</a><div style=\"height:3600px\"></div><p>Last tile</p></body>";
        let page = brave
            .render(from_mime(raw, |_| None).unwrap(), 800, 1)
            .await?;
        assert_eq!(brave.session, session);
        assert_eq!(page.links.len(), 1);
        assert_eq!(page.links[0].url, "https://example.org/new");
        assert_eq!(page.tiles.len(), 3);
        // Compare every pixel with the previous per-tile screenshot method.
        brave
            .call("Page.setWebLifecycleState", json!({"state":"active"}))
            .await?;
        for (tile, y) in page
            .tiles
            .iter()
            .zip((0..page.height).step_by(TILE_HEIGHT as usize))
        {
            let capture = brave
                .call(
                    "Page.captureScreenshot",
                    json!({
                        "format":"png", "captureBeyondViewport":true,
                        "clip":{"x":0,"y":y,"width":800,"height":tile.height(),"scale":1}
                    }),
                )
                .await?;
            let png = STANDARD.decode(capture["data"].as_str().unwrap())?;
            let reference =
                image::load_from_memory_with_format(&png, image::ImageFormat::Png)?.into_rgba8();
            assert_eq!(tile, &reference, "Pixels differ on tile at {y}");
        }
        brave.child.kill().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the local Brave browser; checks real idle shutdown"]
    async fn worker_recovers_from_cancellation_and_shuts_down_when_idle() -> Result<()> {
        let (sender, receiver) = mpsc::channel(1);
        let worker = tokio::spawn(render_worker(receiver));
        let (reply, receive) = oneshot::channel();
        sender
            .send(RenderJob {
                document: from_mime(sample_html(), |_| None).unwrap(),
                width: 800,
                density: 1,
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Worker closed"))?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(receive);
        let (reply, receive) = oneshot::channel();
        sender
            .send(RenderJob {
                document: from_mime(sample_html(), |_| None).unwrap(),
                width: 1000,
                density: 2,
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Worker closed"))?;
        let page = tokio::time::timeout(Duration::from_secs(12), receive).await???;
        assert_eq!(page.width, 1000);
        assert_eq!(page.density, 2);
        assert_eq!(page.links.len(), 1);
        tokio::time::timeout(IDLE_TIMEOUT + Duration::from_secs(2), worker).await??;
        assert!(sender.is_closed(), "Idle renderer stayed alive");
        Ok(())
    }
}
