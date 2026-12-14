use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::ContentBlock;
use rmcp::{
    ServerHandler,
    handler::server::tool::ToolRouter,
    model::{ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::browser::{PAGE, BrowserState, DEFAULT_TIMEOUT, DialogAction, EvalOpts, NavigateOpts, ScreenshotOpts};
use crate::collectors::Query;

mod devtools;

// Clone: rmcp may hand each request its own copy of the server.
#[derive(Clone)]
pub struct BrowserMcp {
    tool_router: ToolRouter<Self>, // tool name -> function
    browser: BrowserState,
}

impl BrowserMcp {
    pub fn new(browser: BrowserState) -> Self {
        // Two generated routers: page tools here, DevTools tools in server/devtools.rs.
        Self {
            tool_router: Self::tool_router() + Self::devtools_router(),
            browser,
        }
    }

    // Action message, plus a fresh snapshot when the agent asked for one.
    async fn reply(&self, msg: String, include_snapshot: Option<bool>) -> Result<String, String> {
        if include_snapshot != Some(true) {
            return Ok(msg);
        }
        let snap = self.browser.snapshot(None, false).await.map_err(err)?;
        Ok(format!("{msg}\n\n## Snapshot\n{snap}"))
    }
}

// Argument names follow chrome-devtools-mcp, so prompts work with either server.

#[derive(Deserialize, JsonSchema)]
pub struct SelectPageArgs {
    /// Page id from list_pages.
    #[serde(rename = "pageId", alias = "index")]
    page_id: u32,
    /// Also bring the tab to the front of the browser window.
    #[serde(rename = "bringToFront")]
    bring_to_front: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NavigateArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// url (default), back, forward or reload.
    r#type: Option<String>,
    /// Target URL (only type=url).
    url: Option<String>,
    /// Bypass the cache on reload.
    ignore_cache: Option<bool>,
    /// accept (default) or dismiss "leave this page?" prompts during the navigation.
    handle_before_unload: Option<String>,
    /// JavaScript to run on each new document before its own scripts.
    init_script: Option<String>,
    /// Maximum wait in milliseconds. 0 or omitted = 30000.
    timeout: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NewPageArgs {
    /// URL to open. Defaults to about:blank.
    url: Option<String>,
    /// Open behind the user's current tab (default true). Pass false to show it.
    background: Option<bool>,
    /// Name of an isolated browser context (own cookies and storage). Same name = same context.
    isolated_context: Option<String>,
    /// Maximum wait in milliseconds. 0 or omitted = 30000.
    timeout: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ClosePageArgs {
    /// Page id from list_pages. Omit to close the selected page.
    #[serde(rename = "pageId", alias = "index")]
    page_id: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// png (default), jpeg or webp.
    format: Option<String>,
    /// 0-100, for jpeg and webp.
    quality: Option<i64>,
    /// Screenshot only this element (uid from take_snapshot).
    uid: Option<u32>,
    /// Capture the whole scrollable page, not just the viewport.
    full_page: Option<bool>,
    /// Transparent background (png only).
    omit_background: Option<bool>,
    /// Save to this file instead of returning the image.
    file_path: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EvaluateArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// JavaScript function, e.g. `() => document.title`, or `(el) => el.innerText` with args.
    function: Option<String>,
    /// Path to a local .js file to run instead of `function`.
    source_path: Option<String>,
    /// function (default): a function declaration, supports args. script: classic script, no args.
    format: Option<String>,
    /// Element uids from take_snapshot, passed to the function in order.
    args: Option<Vec<u32>>,
    /// Older form: a plain expression such as document.title (same as format=script).
    expression: Option<String>,
    /// Save the result to this file instead of returning it.
    file_path: Option<String>,
    /// Dialogs opened by the script: accept (default), dismiss, or text to answer a prompt().
    dialog_action: Option<String>,
    /// Wait for the DOM to settle afterwards. Default true; pass false for read-only scripts.
    wait_for_stable_dom: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConsoleArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Messages per page. Omit for all.
    page_size: Option<usize>,
    /// Page number, 0-based. Used with pageSize.
    page_idx: Option<usize>,
    /// Only these levels, e.g. ["error", "warn"].
    types: Option<Vec<String>>,
    /// Include messages from the previous 3 navigations too.
    include_preserved_messages: Option<bool>,
    /// Include each message's stack trace.
    include_stack_traces: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NetworkArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Requests per page. Omit for all.
    page_size: Option<usize>,
    /// Page number, 0-based. Used with pageSize.
    page_idx: Option<usize>,
    /// Only these types, e.g. ["fetch", "xhr", "document", "script"].
    resource_types: Option<Vec<String>>,
    /// Include requests from the previous 3 navigations too.
    include_preserved_requests: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct MsgArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// msgid from list_console_messages.
    msgid: u32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// reqid from list_network_requests. Omit for the newest request.
    reqid: Option<u32>,
    /// Save the request body to this file instead of returning it.
    request_file_path: Option<String>,
    /// Save the response body to this file instead of returning it.
    response_file_path: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Only the subtree of the first element matching this CSS selector.
    selector: Option<String>,
    /// Show every node, including ignored ones and unnamed wrappers.
    verbose: Option<bool>,
    /// Save to this file instead of returning it.
    file_path: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClickArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Element uid from the latest take_snapshot.
    uid: u32,
    /// Double-click.
    dbl_click: Option<bool>,
    /// Return a fresh snapshot after the action.
    include_snapshot: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UidArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Element uid from the latest take_snapshot.
    uid: u32,
    /// Return a fresh snapshot after the action.
    include_snapshot: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DragArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Element to drag.
    from_uid: u32,
    /// Element to drop onto.
    to_uid: u32,
    /// Return a fresh snapshot after the action.
    include_snapshot: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FillArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Element uid from the latest take_snapshot.
    uid: u32,
    /// Text for inputs; option value or label for <select>; "true"/"false" for checkboxes.
    value: String,
    /// Return a fresh snapshot after the action.
    include_snapshot: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct FormField {
    /// Element uid from the latest take_snapshot.
    uid: u32,
    /// Same as fill's value.
    value: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FillFormArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Fields to fill, in order.
    elements: Vec<FormField>,
    /// Return a fresh snapshot after the action.
    include_snapshot: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TypeArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Text to type into the focused element.
    text: String,
    /// Key to press afterwards, e.g. Enter.
    submit_key: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KeyArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Key or combination: Enter, Tab, Escape, ArrowDown, a, Control+A, Control+Shift+R, Meta+c.
    key: String,
    /// Return a fresh snapshot after the action.
    include_snapshot: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UploadArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// uid of the <input type=file>.
    uid: u32,
    /// Absolute paths of the files.
    file_paths: Vec<String>,
    /// Return a fresh snapshot after the action.
    include_snapshot: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WaitArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Wait until any of these texts is on the page (case-sensitive substring).
    text: Vec<String>,
    /// Maximum wait in milliseconds. 0 or omitted = 5000.
    timeout: Option<u64>,
    /// Only count visible text. By default hidden text counts too.
    visible: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DialogArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// accept or dismiss.
    action: Option<String>,
    /// Older form of action: true = accept.
    accept: Option<bool>,
    /// Text to enter, for prompt() dialogs.
    prompt_text: Option<String>,
}

// Run a page tool with its pageId visible to BrowserState (see browser::PAGE).
pub(crate) async fn on<T>(page_id: Option<u32>, f: impl std::future::Future<Output = T>) -> T {
    PAGE.scope(page_id, f).await
}

fn ms(t: Option<u64>, default: Duration) -> Duration {
    match t {
        None | Some(0) => default,
        Some(ms) => Duration::from_millis(ms),
    }
}

// Tabs, page content, console/network, input.
#[tool_router(router = tool_router)]
impl BrowserMcp {
    /// Check that the server is alive. Returns "pong".
    #[tool]
    async fn ping(&self) -> String {
        "pong".to_string()
    }

    /// List open pages as "pageId: title — url". Ids stay the same until a page closes.
    /// The selected one is marked; tools without pageId act on it.
    #[tool]
    async fn list_pages(&self) -> Result<String, String> {
        self.browser.list_pages().await.map_err(err)
    }

    /// Select a page by its id from list_pages. Tools called without pageId act on it.
    #[tool]
    async fn select_page(&self, Parameters(a): Parameters<SelectPageArgs>) -> Result<String, String> {
        let title = self.browser.select(a.page_id, a.bring_to_front.unwrap_or(false)).await.map_err(err)?;
        Ok(format!("selected: {title}"))
    }

    /// Go to a URL, or back, forward, or reload, in the selected tab.
    #[tool]
    async fn navigate_page(&self, Parameters(a): Parameters<NavigateArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            let url = self
                .browser
                .navigate(NavigateOpts {
                    kind: a.r#type.unwrap_or_else(|| "url".into()),
                    url: a.url,
                    ignore_cache: a.ignore_cache.unwrap_or(false),
                    before_unload: DialogAction::parse(a.handle_before_unload.as_deref()),
                    init_script: a.init_script,
                    timeout: ms(a.timeout, DEFAULT_TIMEOUT),
                })
                .await
                .map_err(err)?;
            Ok(format!("now at {url}"))
        })
        .await
    }

    /// Open a new tab in the background (the user's tab stays in front), select it for later
    /// tools, and load a URL. Its first requests and logs are collected.
    #[tool]
    async fn new_page(&self, Parameters(a): Parameters<NewPageArgs>) -> Result<String, String> {
        let url = a.url.as_deref().unwrap_or("about:blank");
        let url = self
            .browser
            .new_page(url, a.background.unwrap_or(true), a.isolated_context.as_deref(), ms(a.timeout, DEFAULT_TIMEOUT))
            .await
            .map_err(err)?;
        Ok(format!("opened and selected {url}"))
    }

    /// Close a page by id, or the selected page. The last page cannot be closed.
    #[tool]
    async fn close_page(&self, Parameters(a): Parameters<ClosePageArgs>) -> Result<String, String> {
        self.browser.close_page(a.page_id).await.map_err(err)?;
        Ok("closed".to_string())
    }

    /// Screenshot the selected tab, or one element.
    #[tool]
    async fn take_screenshot(&self, Parameters(a): Parameters<ScreenshotArgs>) -> Result<ContentBlock, String> {
        on(a.page_id, async move {
            let format = a.format.unwrap_or_else(|| "png".into());
            let bytes = self
                .browser
                .screenshot(ScreenshotOpts {
                    format: format.clone(),
                    quality: a.quality,
                    uid: a.uid,
                    full_page: a.full_page.unwrap_or(false),
                    omit_background: a.omit_background.unwrap_or(false),
                })
                .await
                .map_err(err)?;
            if let Some(path) = a.file_path {
                std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
                return Ok(ContentBlock::text(format!("screenshot saved to {path}")));
            }
            Ok(ContentBlock::image(STANDARD.encode(&bytes), format!("image/{format}")))
        })
        .await
    }

    /// Run JavaScript in the selected tab and return the result as JSON.
    #[tool]
    async fn evaluate_script(&self, Parameters(a): Parameters<EvaluateArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            let script = a.format.as_deref() == Some("script");
            let (source, is_script) = match (a.function, a.source_path, a.expression) {
                (Some(f), None, None) => (f, script),
                (None, Some(p), None) => (std::fs::read_to_string(&p).map_err(|e| format!("{p}: {e}"))?, script),
                (None, None, Some(e)) => (e, true),
                _ => return Err("give exactly one of function, sourcePath or expression".into()),
            };
            let value = self
                .browser
                .evaluate(EvalOpts {
                    source,
                    is_script,
                    args: a.args.unwrap_or_default(),
                    dialog: DialogAction::parse(a.dialog_action.as_deref()),
                    wait_stable: a.wait_for_stable_dom.unwrap_or(true),
                })
                .await
                .map_err(err)?;
            let json = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
            if let Some(path) = a.file_path {
                std::fs::write(&path, &json).map_err(|e| e.to_string())?;
                return Ok(format!("result saved to {path}"));
            }
            Ok(json)
        })
        .await
    }

    /// Console messages of the selected tab since its last navigation, as "msgid=N [level] text".
    #[tool]
    async fn list_console_messages(&self, Parameters(a): Parameters<ConsoleArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            let q = Query {
                types: a.types.unwrap_or_default(),
                page_size: a.page_size,
                page_idx: a.page_idx.unwrap_or(0),
                include_preserved: a.include_preserved_messages.unwrap_or(false),
                include_stack: a.include_stack_traces.unwrap_or(false),
            };
            self.browser.console(&q).await.map_err(err)
        })
        .await
    }

    /// One console message in full, with its stack trace.
    #[tool]
    async fn get_console_message(&self, Parameters(a): Parameters<MsgArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser.console_get(a.msgid).await.map_err(err)
        })
        .await
    }

    /// Requests of the selected tab since its last navigation, as "reqid=N METHOD url [status]".
    #[tool]
    async fn list_network_requests(&self, Parameters(a): Parameters<NetworkArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            let q = Query {
                types: a.resource_types.unwrap_or_default(),
                page_size: a.page_size,
                page_idx: a.page_idx.unwrap_or(0),
                include_preserved: a.include_preserved_requests.unwrap_or(false),
                include_stack: false,
            };
            self.browser.network(&q).await.map_err(err)
        })
        .await
    }

    /// One request in full: headers (including Cookie), status, and request/response bodies.
    #[tool]
    async fn get_network_request(&self, Parameters(a): Parameters<RequestArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser
                .network_get(a.reqid, a.request_file_path.as_deref(), a.response_file_path.as_deref())
                .await
                .map_err(err)
        })
        .await
    }

    /// How many tabs are being collected and how many entries are buffered.
    #[tool]
    async fn collector_stats(&self) -> String {
        self.browser.collector_stats()
    }

    /// Text tree of the page's accessibility nodes, each with a uid for click, fill, etc.
    /// Take a new snapshot after the page changes.
    #[tool]
    async fn take_snapshot(&self, Parameters(a): Parameters<SnapshotArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            let text = self
                .browser
                .snapshot(a.selector.as_deref(), a.verbose.unwrap_or(false))
                .await
                .map_err(err)?;
            if let Some(path) = a.file_path {
                std::fs::write(&path, &text).map_err(|e| e.to_string())?;
                return Ok(format!("snapshot saved to {path}"));
            }
            Ok(text)
        })
        .await
    }

    /// Click an element (real mouse events at its centre).
    #[tool]
    async fn click(&self, Parameters(a): Parameters<ClickArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            let msg = self.browser.click(a.uid, a.dbl_click.unwrap_or(false)).await.map_err(err)?;
            self.reply(format!("uid {}: {msg}", a.uid), a.include_snapshot).await
        })
        .await
    }

    /// Move the mouse over an element.
    #[tool]
    async fn hover(&self, Parameters(a): Parameters<UidArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            let msg = self.browser.hover(a.uid).await.map_err(err)?;
            self.reply(format!("uid {}: {msg}", a.uid), a.include_snapshot).await
        })
        .await
    }

    /// Drag an element onto another element.
    #[tool]
    async fn drag(&self, Parameters(a): Parameters<DragArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            let msg = self.browser.drag(a.from_uid, a.to_uid).await.map_err(err)?;
            self.reply(format!("uid {} onto uid {}: {msg}", a.from_uid, a.to_uid), a.include_snapshot).await
        })
        .await
    }

    /// Set an input, textarea or contenteditable's text, choose a <select> option, or check a box.
    #[tool]
    async fn fill(&self, Parameters(a): Parameters<FillArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser.fill(a.uid, &a.value).await.map_err(err)?;
            self.reply(format!("filled uid {}", a.uid), a.include_snapshot).await
        })
        .await
    }

    /// Fill several form fields in one call. Prefer this over many fill calls.
    #[tool]
    async fn fill_form(&self, Parameters(a): Parameters<FillFormArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            let fields: Vec<(u32, String)> = a.elements.into_iter().map(|f| (f.uid, f.value)).collect();
            self.browser.fill_form(&fields).await.map_err(err)?;
            self.reply(format!("filled {} fields", fields.len()), a.include_snapshot).await
        })
        .await
    }

    /// Type text into the focused element, then optionally press a key.
    #[tool]
    async fn type_text(&self, Parameters(a): Parameters<TypeArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser.type_text(&a.text, a.submit_key.as_deref()).await.map_err(err)?;
            Ok("typed".to_string())
        })
        .await
    }

    /// Press a key or combination on the focused element.
    #[tool]
    async fn press_key(&self, Parameters(a): Parameters<KeyArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser.press_key(&a.key).await.map_err(err)?;
            self.reply(format!("pressed {}", a.key), a.include_snapshot).await
        })
        .await
    }

    /// Set the files of a file input.
    #[tool]
    async fn upload_file(&self, Parameters(a): Parameters<UploadArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            let n = a.file_paths.len();
            self.browser.upload_file(a.uid, a.file_paths).await.map_err(err)?;
            self.reply(format!("set {n} file(s) on uid {}", a.uid), a.include_snapshot).await
        })
        .await
    }

    /// Wait until any of the texts appears on the selected page.
    #[tool]
    async fn wait_for(&self, Parameters(a): Parameters<WaitArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            let found = self
                .browser
                .wait_for(&a.text, a.visible.unwrap_or(false), ms(a.timeout, Duration::from_secs(5)))
                .await
                .map_err(err)?;
            Ok(format!("found {found:?}"))
        })
        .await
    }

    /// Accept or dismiss an open alert, confirm or prompt dialog.
    #[tool]
    async fn handle_dialog(&self, Parameters(a): Parameters<DialogArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            let accept = match (a.action.as_deref(), a.accept) {
                (Some("accept"), _) | (None, Some(true)) => true,
                (Some("dismiss"), _) | (None, Some(false)) => false,
                (Some(other), _) => return Err(format!("action must be accept or dismiss, not {other:?}")),
                (None, None) => return Err("give action: accept or dismiss".into()),
            };
            self.browser.handle_dialog(accept, a.prompt_text).await.map_err(err)?;
            Ok(if accept { "accepted" } else { "dismissed" }.to_string())
        })
        .await
    }
}

// Tool errors go back as text with isError: true, so the agent sees the
// message and knows the call failed. {e:#} includes the error's causes.
fn err(e: anyhow::Error) -> String {
    chain(&e)
}

// "outer: cause: root", skipping causes whose text is already shown
// (chromiumoxide wraps errors with their own message).
pub(crate) fn chain(e: &anyhow::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    for c in e.chain() {
        let s = c.to_string();
        if !parts.iter().any(|p| p.contains(&s)) {
            parts.push(s);
        }
    }
    parts.join(": ")
}

// Generates tools/list and tools/call from self.tool_router.
// Bare #[tool_handler] compiles but ignores the field -> empty tool list.
#[tool_handler(router = self.tool_router)]
impl ServerHandler for BrowserMcp {
    // Sent in the initialize handshake: "I support tools".
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}
