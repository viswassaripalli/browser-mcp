use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chromiumoxide::cdp::browser_protocol::browser::BrowserContextId;
use chromiumoxide::cdp::browser_protocol::page::{
    AddScriptToEvaluateOnNewDocumentParams, BringToFrontParams, CaptureScreenshotFormat, CaptureScreenshotParams, GetLayoutMetricsParams, DialogType,
    EventJavascriptDialogOpening, GetNavigationHistoryParams, HandleJavaScriptDialogParams,
    EventLoadEventFired, NavigateParams, NavigateToHistoryEntryParams, ReloadParams, Viewport,
};
use chromiumoxide::cdp::browser_protocol::target::{
    CloseTargetParams, CreateBrowserContextParams, CreateTargetParams, GetTargetsParams, TargetId, TargetInfo,
};
use chromiumoxide::cdp::js_protocol::runtime::{
    CallArgument, CallFunctionOnParams, EvaluateParams, ExceptionDetails,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chromiumoxide::cdp::browser_protocol::dom::Rgba;
use chromiumoxide::cdp::browser_protocol::emulation::SetDefaultBackgroundColorOverrideParams;
use chromiumoxide::{Browser, Page};
use futures::StreamExt;
use tokio::sync::Mutex;

use crate::collectors::{Collectors, Query};

mod devtools;
mod input;

pub use devtools::EmulateSettings;

#[derive(Clone)]
pub struct BrowserState {
    url: String,
    browser: Arc<Mutex<Browser>>,
    selected: Arc<Mutex<Option<TargetId>>>,
    collectors: Collectors,
    // Per tab: uid <-> DOM node from snapshots. std Mutex: never held across .await.
    uids: Arc<std::sync::Mutex<HashMap<TargetId, crate::snapshot::Uids>>>,
    // Stable page ids for this session: 1, 2, 3… per tab, never reused.
    page_ids: Arc<std::sync::Mutex<PageIds>>,
    // isolatedContext name -> browser context, for new_page.
    contexts: Arc<Mutex<HashMap<String, BrowserContextId>>>,
    // Recordings in progress (trace, screencast) and logpoints.
    devtools: devtools::State,
}

/// What to do with alert/confirm/prompt dialogs that open during a call.
#[derive(Clone)]
pub enum DialogAction {
    Accept,
    Dismiss,
    Prompt(String),
}

impl DialogAction {
    pub fn parse(s: Option<&str>) -> Self {
        match s {
            None | Some("accept") => Self::Accept,
            Some("dismiss") => Self::Dismiss,
            Some(text) => Self::Prompt(text.to_string()),
        }
    }
}

pub struct NavigateOpts {
    pub kind: String, // url | back | forward | reload
    pub url: Option<String>,
    pub ignore_cache: bool,
    pub before_unload: DialogAction,
    pub init_script: Option<String>,
    pub timeout: Duration,
}

pub struct ScreenshotOpts {
    pub format: String, // png | jpeg | webp
    pub quality: Option<i64>,
    pub uid: Option<u32>,
    pub full_page: bool,
    pub omit_background: bool,
}

pub struct EvalOpts {
    pub source: String,
    pub is_script: bool, // classic script instead of a function declaration
    pub args: Vec<u32>,  // element uids passed to the function
    pub dialog: DialogAction,
    pub wait_stable: bool,
}

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

tokio::task_local! {
    /// The pageId of the tool call being run. The server wraps each page tool
    /// in `PAGE.scope(page_id, ..)`; `current()` uses it, else the selected tab.
    /// Task-local, so parallel calls each see their own.
    pub static PAGE: Option<u32>;
}

#[derive(Default)]
struct PageIds {
    by_target: HashMap<TargetId, u32>,
    by_id: HashMap<u32, TargetId>,
    next: u32,
}

impl PageIds {
    fn id(&mut self, t: &TargetId) -> u32 {
        if let Some(id) = self.by_target.get(t) {
            return *id;
        }
        self.next += 1;
        self.by_target.insert(t.clone(), self.next);
        self.by_id.insert(self.next, t.clone());
        self.next
    }
}

impl BrowserState {
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let (mut browser, mut handler) = Browser::connect(url).await?;

        // Drive CDP events forever; task owns only `handler`.
        tokio::spawn(async move {
            while let Some(_) = handler.next().await {}
        });

        // Learn existing tabs; they register a moment after this returns.
        browser.fetch_targets().await?;
        tokio::time::sleep(Duration::from_millis(300)).await;

        Ok(Self {
            url: url.trim_end_matches('/').to_string(),
            browser: Arc::new(Mutex::new(browser)),
            selected: Arc::new(Mutex::new(None)),
            collectors: Collectors::default(),
            uids: Default::default(),
            page_ids: Default::default(),
            contexts: Default::default(),
            devtools: Default::default(),
        })
    }

    // ---- tabs ----

    // Real tabs only (no service workers, iframes, extensions), in list order.
    async fn tabs(&self) -> anyhow::Result<Vec<TargetInfo>> {
        Ok(self.targets().await?.into_iter().filter(|t| t.r#type == "page").collect())
    }

    // Stable id of a tab, assigned the first time this session sees it.
    fn page_id(&self, t: &TargetId) -> u32 {
        self.page_ids.lock().unwrap().id(t)
    }

    fn target_for(&self, page_id: u32) -> anyhow::Result<TargetId> {
        self.page_ids
            .lock()
            .unwrap()
            .by_id
            .get(&page_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown pageId {page_id}; call list_pages"))
    }

    pub async fn select(&self, page_id: u32, bring_to_front: bool) -> anyhow::Result<String> {
        let target = self.target_for(page_id)?;
        let page = self.page_of(&target).await?;
        *self.selected.lock().await = Some(target);
        if bring_to_front {
            page.execute(BringToFrontParams::default()).await?;
        }
        Ok(page.get_title().await.ok().flatten().unwrap_or_default())
    }

    // The tab this call acts on: its pageId if it gave one, else the selected tab.
    async fn target(&self) -> anyhow::Result<TargetId> {
        if let Ok(Some(id)) = PAGE.try_with(|p| *p) {
            return self.target_for(id);
        }
        let id = self.selected.lock().await.clone(); // lock released at `;`
        id.ok_or_else(|| anyhow::anyhow!("no tab selected; call select_page or pass pageId"))
    }

    // Page handle for a tab, and start collecting it (once). Collect only
    // tabs the agent works with: keeps memory flat.
    async fn page_of(&self, target: &TargetId) -> anyhow::Result<Page> {
        let page = self
            .browser
            .lock()
            .await
            .get_page(target.clone())
            .await
            .map_err(|_| anyhow::anyhow!("page {} is closed; call list_pages", self.page_id(target)))?;
        self.collectors.attach(page.clone()).await?;
        Ok(page)
    }

    // The tab this call acts on, as a Page. Every acting tool starts here.
    pub async fn current(&self) -> anyhow::Result<Page> {
        let target = self.target().await?;
        self.page_of(&target).await
    }

    async fn selected_id(&self) -> anyhow::Result<String> {
        let target = self.target().await?;
        self.page_of(&target).await?; // make sure it is collected
        Ok(target.inner().clone())
    }

    pub async fn navigate(&self, o: NavigateOpts) -> anyhow::Result<String> {
        let page = self.current().await?;
        if let Some(src) = &o.init_script {
            page.execute(AddScriptToEvaluateOnNewDocumentParams::new(src.clone())).await?;
        }
        let nav = async {
            match o.kind.as_str() {
                "url" => {
                    let url = o.url.as_deref().ok_or_else(|| anyhow::anyhow!("type=url needs url"))?;
                    goto(&page, url).await?;
                }
                "reload" => {
                    let mut loaded = page.event_listener::<EventLoadEventFired>().await?;
                    let mut p = ReloadParams::default();
                    p.ignore_cache = Some(o.ignore_cache);
                    page.execute(p).await?;
                    loaded.next().await;
                }
                "back" | "forward" => {
                    let h = page.execute(GetNavigationHistoryParams::default()).await?;
                    let step = if o.kind == "back" { -1 } else { 1 };
                    let i = h.result.current_index + step;
                    let entry = usize::try_from(i)
                        .ok()
                        .and_then(|i| h.result.entries.get(i))
                        .ok_or_else(|| anyhow::anyhow!("no history entry to go {}", o.kind))?;
                    page.execute(NavigateToHistoryEntryParams::new(entry.id)).await?;
                    // Pages restored from the back/forward cache fire no load
                    // event, so poll for the new URL and a ready document.
                    loop {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        let ready = page
                            .evaluate("document.readyState")
                            .await
                            .ok()
                            .and_then(|r| r.into_value::<String>().ok());
                        let url = page.url().await.ok().flatten();
                        if ready.as_deref() == Some("complete") && url.as_deref() == Some(entry.url.as_str()) {
                            break;
                        }
                    }
                }
                other => anyhow::bail!("unknown type {other:?}: use url, back, forward or reload"),
            }
            anyhow::Ok(())
        };
        // beforeunload prompts from the old page would block the navigation.
        with_dialogs(&page, o.before_unload, true, async {
            tokio::time::timeout(o.timeout, nav)
                .await
                .map_err(|_| anyhow::anyhow!("navigation took longer than {}ms", o.timeout.as_millis()))?
        })
        .await?;
        Ok(location(&page).await)
    }

    // Open a tab, start collecting, then load the URL, so even the first
    // request and console message are recorded. The new tab is selected.
    pub async fn new_page(
        &self,
        url: &str,
        background: bool,
        isolated: Option<&str>,
        timeout: Duration,
    ) -> anyhow::Result<String> {
        let mut params = CreateTargetParams::new("about:blank");
        params.background = Some(background);
        if let Some(name) = isolated {
            params.browser_context_id = Some(self.context(name).await?);
        }
        let page = self.browser.lock().await.new_page(params).await?;
        let previous = self.selected.lock().await.replace(page.target_id().clone());
        let id = self.page_id(page.target_id());
        self.collectors.attach(page.clone()).await?;
        if url != "about:blank" {
            let loaded = tokio::time::timeout(timeout, goto(&page, url))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("page load took longer than {}ms", timeout.as_millis())));
            if let Err(e) = loaded {
                // Don't leave a broken tab open and selected.
                let target = page.target_id().clone();
                let _ = self.browser.lock().await.execute(CloseTargetParams::new(target)).await;
                *self.selected.lock().await = previous;
                return Err(e);
            }
        }
        Ok(format!("pageId={id} {}", location(&page).await))
    }

    // Browser context for an isolatedContext name, created on first use.
    async fn context(&self, name: &str) -> anyhow::Result<BrowserContextId> {
        let mut contexts = self.contexts.lock().await;
        if let Some(id) = contexts.get(name) {
            return Ok(id.clone());
        }
        let resp = self
            .browser
            .lock()
            .await
            .execute(CreateBrowserContextParams::default())
            .await?;
        let id = resp.result.browser_context_id.clone();
        contexts.insert(name.to_string(), id.clone());
        Ok(id)
    }

    // Close the tab with this pageId, or the selected one.
    pub async fn close_page(&self, page_id: Option<u32>) -> anyhow::Result<()> {
        let id = match page_id {
            Some(p) => self.target_for(p)?,
            None => self
                .selected
                .lock()
                .await
                .clone()
                .ok_or_else(|| anyhow::anyhow!("no tab selected; pass pageId or call select_page"))?,
        };
        if self.tabs().await?.len() <= 1 {
            anyhow::bail!("the last open page cannot be closed");
        }
        // Browser-level close: Page.close loses its session mid-reply.
        self.browser.lock().await.execute(CloseTargetParams::new(id.clone())).await?;
        self.uids.lock().unwrap().remove(&id);
        let mut sel = self.selected.lock().await;
        if sel.as_ref() == Some(&id) {
            *sel = None;
        }
        Ok(())
    }

    // ---- screenshot and JavaScript ----

    pub async fn screenshot(&self, o: ScreenshotOpts) -> anyhow::Result<Vec<u8>> {
        let page = self.current().await?;
        let format = match o.format.as_str() {
            "png" => CaptureScreenshotFormat::Png,
            "jpeg" => CaptureScreenshotFormat::Jpeg,
            "webp" => CaptureScreenshotFormat::Webp,
            other => anyhow::bail!("unknown format {other:?}: use png, jpeg or webp"),
        };
        // Raw Page.captureScreenshot: chromiumoxide's page.screenshot() first
        // activates the tab, which would pull it in front of the user's tab.
        let mut p = CaptureScreenshotParams::builder().format(format);
        if let Some(q) = o.quality {
            p = p.quality(q);
        }
        if let Some(uid) = o.uid {
            // Element box in page coordinates.
            const JS: &str = "function() {
                const el = this.nodeType === 1 ? this : this.parentElement;
                el.scrollIntoView({block: 'center', inline: 'center'});
                const r = el.getBoundingClientRect();
                let x = r.x, y = r.y, w = el.ownerDocument.defaultView;
                for (; w.frameElement; w = w.parent) {
                    const f = w.frameElement, fr = f.getBoundingClientRect();
                    x += fr.x + f.clientLeft; y += fr.y + f.clientTop;
                }
                return [x + w.scrollX, y + w.scrollY, r.width, r.height];
            }";
            let v = self.call_on(uid, JS, serde_json::Value::Null).await?;
            let [x, y, width, height]: [f64; 4] = serde_json::from_value(v)?;
            p = p.clip(Viewport { x, y, width, height, scale: 1.0 }).capture_beyond_viewport(true);
        } else if o.full_page {
            let m = page.execute(GetLayoutMetricsParams::default()).await?;
            let size = &m.result.css_content_size;
            p = p
                .clip(Viewport { x: 0.0, y: 0.0, width: size.width, height: size.height, scale: 1.0 })
                .capture_beyond_viewport(true);
        }
        if o.omit_background {
            let clear = Rgba { r: 0, g: 0, b: 0, a: Some(0.0) };
            page.execute(SetDefaultBackgroundColorOverrideParams::builder().color(clear).build()).await?;
        }
        let shot = page.execute(p.build()).await;
        if o.omit_background {
            let _ = page.execute(SetDefaultBackgroundColorOverrideParams::default()).await;
        }
        Ok(STANDARD.decode(AsRef::<str>::as_ref(&shot?.result.data))?)
    }

    pub async fn evaluate(&self, o: EvalOpts) -> anyhow::Result<serde_json::Value> {
        let page = self.current().await?;
        let run = async {
            if o.is_script {
                if !o.args.is_empty() {
                    anyhow::bail!("args need format=function");
                }
                let p = EvaluateParams::builder()
                    .expression(o.source.clone())
                    .return_by_value(true)
                    .await_promise(true)
                    .build()
                    .map_err(anyhow::Error::msg)?;
                let r = page.execute(p).await?;
                check_exception(&r.result.exception_details)?;
                return Ok(r.result.result.value.clone().unwrap_or(serde_json::Value::Null));
            }
            // Function declaration: call it with `this` = window and uids as arguments.
            let global = page
                .execute(EvaluateParams::builder().expression("globalThis").build().map_err(anyhow::Error::msg)?)
                .await?;
            let global_id = global
                .result
                .result
                .object_id
                .clone()
                .ok_or_else(|| anyhow::anyhow!("page has no global object"))?;
            let mut call = CallFunctionOnParams::builder()
                .function_declaration(o.source.clone())
                .object_id(global_id)
                .return_by_value(true)
                .await_promise(true);
            for uid in &o.args {
                let obj = self.object_for(*uid).await?;
                call = call.argument(CallArgument::builder().object_id(obj).build());
            }
            let r = page.execute(call.build().map_err(anyhow::Error::msg)?).await?;
            check_exception(&r.result.exception_details)?;
            Ok(r.result.result.value.clone().unwrap_or(serde_json::Value::Null))
        };
        let value = with_dialogs(&page, o.dialog, false, run).await?;
        if o.wait_stable {
            wait_dom_stable(&page).await;
        }
        Ok(value)
    }

    pub async fn handle_dialog(&self, accept: bool, prompt_text: Option<String>) -> anyhow::Result<()> {
        let mut params = HandleJavaScriptDialogParams::builder().accept(accept);
        if let Some(t) = prompt_text {
            params = params.prompt_text(t);
        }
        let page = self.current().await?;
        page.execute(params.build().map_err(anyhow::Error::msg)?).await?;
        Ok(())
    }

    // ---- collected console and network ----

    pub async fn console(&self, q: &Query) -> anyhow::Result<String> {
        let id = self.selected_id().await?;
        self.collectors.console(&id, q).ok_or_else(not_collecting)
    }

    pub async fn console_get(&self, msgid: u32) -> anyhow::Result<String> {
        let id = self.selected_id().await?;
        self.collectors
            .console_get(&id, msgid)
            .ok_or_else(|| anyhow::anyhow!("no console message {msgid}; call list_console_messages"))
    }

    pub async fn network(&self, q: &Query) -> anyhow::Result<String> {
        let id = self.selected_id().await?;
        self.collectors.network(&id, q).ok_or_else(not_collecting)
    }

    pub fn collector_stats(&self) -> String {
        self.collectors.stats()
    }

    // Tab list straight from Chrome: no JS, works for sleeping tabs.
    // Not fetch_targets: that rebuilds every Page and ends their event streams.
    pub async fn targets(&self) -> anyhow::Result<Vec<TargetInfo>> {
        let resp = self.browser.lock().await.execute(GetTargetsParams::default()).await?;
        Ok(resp.result.target_infos.clone())
    }

    pub async fn list_pages(&self) -> anyhow::Result<String> {
        let selected = self.selected.lock().await.clone();
        let mut out = String::new();
        for t in self.tabs().await? {
            let id = self.page_id(&t.target_id);
            let mark = if selected.as_ref() == Some(&t.target_id) { " [selected]" } else { "" };
            out.push_str(&format!("{id}: {} — {}{mark}\n", t.title, t.url));
        }
        Ok(out)
    }
}

// Navigate and wait for the load event. Network errors (refused, DNS,
// invalid URL) fail at once instead of waiting out the timeout.
async fn goto(page: &Page, url: &str) -> anyhow::Result<()> {
    // Chrome neither fails nor loads a URL without a scheme ("example.com").
    let scheme = url.split_once(':').map(|(s, _)| s).unwrap_or("");
    let valid = !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    if !valid {
        anyhow::bail!("{url:?} is not a URL; include the scheme, e.g. https://{url}");
    }
    let mut loaded = page.event_listener::<EventLoadEventFired>().await?;
    let r = page
        .execute(NavigateParams::new(url))
        .await
        .map_err(|e| anyhow::anyhow!("cannot open {url:?}: {}", crate::server::chain(&anyhow::Error::from(e))))?;
    if let Some(err) = r.result.error_text.as_deref().filter(|e| !e.is_empty()) {
        anyhow::bail!("{url}: {err}");
    }
    // No loader: same-document navigation (e.g. #anchor), nothing to load.
    if r.result.loader_id.is_some() {
        loaded.next().await;
    }
    Ok(())
}

// The page's real current URL. Chrome's cached target URL can lag behind.
async fn location(page: &Page) -> String {
    match page.evaluate("location.href").await.ok().and_then(|v| v.into_value::<String>().ok()) {
        Some(url) => url,
        None => page.url().await.ok().flatten().unwrap_or_default(),
    }
}

fn not_collecting() -> anyhow::Error {
    anyhow::anyhow!("not collecting this tab; call select_page or new_page first")
}

fn check_exception(ex: &Option<ExceptionDetails>) -> anyhow::Result<()> {
    if let Some(ex) = ex {
        let detail = ex
            .exception
            .as_ref()
            .and_then(|e| e.description.clone())
            .unwrap_or_else(|| ex.text.clone());
        anyhow::bail!("{detail}");
    }
    Ok(())
}

// Run `fut` while answering dialogs the page opens, so the page never stays blocked.
// `before_unload_only`: answer only "leave this page?" prompts (for navigation).
async fn with_dialogs<T>(
    page: &Page,
    action: DialogAction,
    before_unload_only: bool,
    fut: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let mut dialogs = page.event_listener::<EventJavascriptDialogOpening>().await?;
    let p = page.clone();
    let task = tokio::spawn(async move {
        while let Some(ev) = dialogs.next().await {
            if before_unload_only && !matches!(ev.r#type, DialogType::Beforeunload) {
                continue;
            }
            let params = HandleJavaScriptDialogParams::builder();
            let params = match &action {
                DialogAction::Accept => params.accept(true),
                DialogAction::Dismiss => params.accept(false),
                DialogAction::Prompt(t) => params.accept(true).prompt_text(t.clone()),
            };
            if let Ok(params) = params.build() {
                let _ = p.execute(params).await;
            }
        }
    });
    let out = fut.await;
    task.abort();
    out
}

// Wait until the DOM has had no changes for 300ms (at most 3s).
async fn wait_dom_stable(page: &Page) {
    const JS: &str = "new Promise(done => {
        let quiet, cap, o;
        const end = () => { o.disconnect(); clearTimeout(quiet); clearTimeout(cap); done(true); };
        o = new MutationObserver(() => { clearTimeout(quiet); quiet = setTimeout(end, 300); });
        cap = setTimeout(end, 3000);
        quiet = setTimeout(end, 300);
        o.observe(document, {subtree: true, childList: true, attributes: true, characterData: true});
    })";
    if let Ok(p) = EvaluateParams::builder().expression(JS).await_promise(true).return_by_value(true).build() {
        let _ = page.execute(p).await;
    }
}
