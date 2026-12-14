use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::emulation::SetFocusEmulationEnabledParams;
use chromiumoxide::cdp::browser_protocol::network::{
    self, EventLoadingFailed, EventRequestWillBeSent, EventResponseReceived, Headers,
};
use chromiumoxide::cdp::browser_protocol::page::EventFrameNavigated;
use chromiumoxide::cdp::js_protocol::runtime::{
    self, EventConsoleApiCalled, EventExceptionThrown, ExceptionDetails, RemoteObject, StackTrace,
};
use futures::StreamExt;

pub struct ConsoleEntry {
    pub id: u32,
    pub nav: u32, // which navigation of the tab it belongs to
    pub level: Box<str>, // log, warn, error
    pub text: Box<str>,
    pub stack: Option<Box<str>>,
}

pub struct NetworkEntry {
    pub id: u32,
    pub nav: u32,
    pub request_id: Box<str>,
    pub method: Box<str>,
    pub url: Box<str>,
    pub resource_type: Box<str>, // document, fetch, xhr, script, ...
    pub status: Option<u16>,
    pub status_text: Option<Box<str>>,
    pub mime_type: Option<Box<str>>,
    pub error: Option<Box<str>>,
    pub has_post_data: bool,
    // Kept from the request event: Chrome drops it after the next navigation.
    pub post_data: Option<Box<str>>,
    pub request_headers: Box<str>,
    pub response_headers: Option<Box<str>>,
}

#[derive(Default)]
pub struct TabBuffer {
    pub nav: u32,
    next_msg: u32,
    next_req: u32,
    pub console: VecDeque<ConsoleEntry>,
    pub network: VecDeque<NetworkEntry>,
}

// Drop the oldest entry when full, so memory never grows past `cap`.
pub fn push_capped<T>(buf: &mut VecDeque<T>, item: T, cap: usize) {
    if buf.len() >= cap {
        buf.pop_front();
    }
    buf.push_back(item);
}

pub const CONSOLE_CAP: usize = 10_000;
pub const NETWORK_CAP: usize = 1_000;
pub const TEXT_CAP: usize = 2_000; // max chars per message
const HEADERS_CAP: usize = 4_000;
const BODY_CAP: usize = 10_000;
const KEEP_NAVS: u32 = 3; // "preserved" = the last 3 navigations, like Node

// Char-based, so it never cuts a multi-byte character in half.
// Marks a cut with "…" so the agent knows text is missing.
pub fn truncate(s: &str, max: usize) -> Box<str> {
    let mut chars = s.chars();
    let mut out: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out.into_boxed_str()
}

/// What network_get knows about one request.
pub struct RequestDetail {
    pub text: String,
    pub request_id: String,
    pub has_post_data: bool,
    pub post_data: Option<String>,
}

/// Filters and paging for the list tools.
pub struct Query {
    pub types: Vec<String>,
    pub page_size: Option<usize>,
    pub page_idx: usize,
    pub include_preserved: bool,
    pub include_stack: bool,
}

// target id -> that tab's buffers.
// std Mutex: every lock is short and never held across `.await`.
type Tabs = Arc<Mutex<HashMap<String, Arc<Mutex<TabBuffer>>>>>;

#[derive(Clone, Default)]
pub struct Collectors {
    tabs: Tabs,
}

impl Collectors {
    // Start collecting for a tab. Calling it again for the same tab does nothing.
    pub async fn attach(&self, page: Page) -> anyhow::Result<()> {
        let id = page.target_id().inner().clone();
        let buf = {
            let mut tabs = self.tabs.lock().unwrap();
            if tabs.contains_key(&id) {
                return Ok(());
            }
            let buf = Arc::new(Mutex::new(TabBuffer::default()));
            tabs.insert(id.clone(), buf.clone());
            buf
        }; // registry lock released here, before any .await

        // Open the streams before enabling, so no early event is missed.
        let mut console = page.event_listener::<EventConsoleApiCalled>().await?;
        let mut exceptions = page.event_listener::<EventExceptionThrown>().await?;
        let mut requests = page.event_listener::<EventRequestWillBeSent>().await?;
        let mut responses = page.event_listener::<EventResponseReceived>().await?;
        let mut failures = page.event_listener::<EventLoadingFailed>().await?;
        let mut navigations = page.event_listener::<EventFrameNavigated>().await?;
        page.execute(runtime::EnableParams::default()).await?;
        page.execute(network::EnableParams::default()).await?;
        // A background tab that was never shown drops mouse clicks unless it
        // believes it has focus. Lets the agent work behind the user's tab.
        page.execute(SetFocusEmulationEnabledParams::new(true)).await?;

        let tabs = self.tabs.clone();
        tokio::spawn(async move {
            loop {
                // Wait for whichever stream has an event first.
                // A stream yields None when the tab is gone: stop then.
                tokio::select! {
                    ev = console.next() => {
                        let Some(ev) = ev else { break };
                        let mut b = buf.lock().unwrap();
                        b.next_msg += 1;
                        let entry = ConsoleEntry {
                            id: b.next_msg,
                            nav: b.nav,
                            level: ev.r#type.as_ref().into(),
                            text: truncate(&console_text(&ev.args), TEXT_CAP),
                            stack: ev.stack_trace.as_ref().map(|s| truncate(&stack_text(s), TEXT_CAP)),
                        };
                        push_capped(&mut b.console, entry, CONSOLE_CAP);
                    }
                    // Uncaught errors and unhandled promise rejections.
                    ev = exceptions.next() => {
                        let Some(ev) = ev else { break };
                        let (text, stack) = exception_text(&ev.exception_details);
                        let mut b = buf.lock().unwrap();
                        b.next_msg += 1;
                        let entry = ConsoleEntry {
                            id: b.next_msg,
                            nav: b.nav,
                            level: "error".into(),
                            text: truncate(&text, TEXT_CAP),
                            stack: stack.map(|s| truncate(&s, TEXT_CAP)),
                        };
                        push_capped(&mut b.console, entry, CONSOLE_CAP);
                    }
                    ev = requests.next() => {
                        let Some(ev) = ev else { break };
                        let mut b = buf.lock().unwrap();
                        b.next_req += 1;
                        let entry = NetworkEntry {
                            id: b.next_req,
                            nav: b.nav,
                            request_id: ev.request_id.inner().as_str().into(),
                            method: ev.request.method.as_str().into(),
                            url: truncate(&ev.request.url, TEXT_CAP),
                            resource_type: ev
                                .r#type
                                .as_ref()
                                .map(|t| t.as_ref().to_lowercase())
                                .unwrap_or_else(|| "other".into())
                                .into(),
                            status: None,
                            status_text: None,
                            mime_type: None,
                            error: None,
                            has_post_data: ev.request.has_post_data.unwrap_or(false),
                            post_data: post_data(&ev.request.post_data_entries),
                            request_headers: headers_text(&ev.request.headers),
                            response_headers: None,
                        };
                        push_capped(&mut b.network, entry, NETWORK_CAP);
                    }
                    ev = responses.next() => {
                        let Some(ev) = ev else { break };
                        let mut b = buf.lock().unwrap();
                        if let Some(e) = find(&mut b.network, ev.request_id.inner()) {
                            e.status = u16::try_from(ev.response.status).ok();
                            e.status_text = Some(truncate(&ev.response.status_text, 200));
                            e.mime_type = Some(truncate(&ev.response.mime_type, 200));
                            e.response_headers = Some(headers_text(&ev.response.headers));
                        }
                    }
                    ev = failures.next() => {
                        let Some(ev) = ev else { break };
                        let mut b = buf.lock().unwrap();
                        if let Some(e) = find(&mut b.network, ev.request_id.inner()) {
                            e.error = Some(truncate(&ev.error_text, TEXT_CAP));
                        }
                    }
                    ev = navigations.next() => {
                        let Some(ev) = ev else { break };
                        if ev.frame.parent_id.is_none() {
                            // Main frame navigated: start a new "since last navigation" window.
                            let mut b = buf.lock().unwrap();
                            b.nav += 1;
                            // The request that loaded this document belongs to the new navigation.
                            let loader = ev.frame.loader_id.inner().clone();
                            let nav = b.nav;
                            if let Some(e) = find(&mut b.network, &loader) {
                                e.nav = nav;
                            }
                            // Forget navigations older than the preserved window.
                            let oldest = nav.saturating_sub(KEEP_NAVS);
                            b.console.retain(|e| e.nav >= oldest);
                            b.network.retain(|e| e.nav >= oldest);
                        }
                    }
                }
            }
            // Tab closed: removing it from the map drops its buffers.
            tabs.lock().unwrap().remove(&id);
        });
        Ok(())
    }

    fn tab(&self, id: &str) -> Option<Arc<Mutex<TabBuffer>>> {
        self.tabs.lock().unwrap().get(id).cloned()
    }

    pub fn console(&self, id: &str, q: &Query) -> Option<String> {
        let buf = self.tab(id)?;
        let b = buf.lock().unwrap();
        let items: Vec<&ConsoleEntry> = b
            .console
            .iter()
            .filter(|e| q.include_preserved || e.nav == b.nav)
            .filter(|e| q.types.is_empty() || q.types.iter().any(|t| t == &*e.level || (t == "warn" && &*e.level == "warning")))
            .collect();
        Some(page_out(&items, q, "messages", |e, out| {
            let _ = writeln!(out, "msgid={} [{}] {}", e.id, e.level, e.text);
            if q.include_stack {
                if let Some(s) = &e.stack {
                    let _ = writeln!(out, "{s}");
                }
            }
        }))
    }

    pub fn console_get(&self, id: &str, msgid: u32) -> Option<String> {
        let buf = self.tab(id)?;
        let b = buf.lock().unwrap();
        let e = b.console.iter().find(|e| e.id == msgid)?;
        let mut out = format!("msgid={}\nlevel: {}\ntext: {}\n", e.id, e.level, e.text);
        if let Some(s) = &e.stack {
            let _ = write!(out, "stack trace:\n{s}\n");
        }
        Some(out)
    }

    pub fn network(&self, id: &str, q: &Query) -> Option<String> {
        let buf = self.tab(id)?;
        let b = buf.lock().unwrap();
        let items: Vec<&NetworkEntry> = b
            .network
            .iter()
            .filter(|e| q.include_preserved || e.nav == b.nav)
            .filter(|e| q.types.is_empty() || q.types.iter().any(|t| t == &*e.resource_type))
            .collect();
        Some(page_out(&items, q, "requests", |e, out| {
            let _ = writeln!(out, "reqid={} {} {} [{}]", e.id, e.method, e.url, status_text(e));
        }))
    }

    /// Detail of one request (newest if `reqid` is None) and its CDP request id,
    /// so the caller can fetch the bodies from Chrome.
    pub fn network_get(&self, id: &str, reqid: Option<u32>) -> Option<RequestDetail> {
        let buf = self.tab(id)?;
        let b = buf.lock().unwrap();
        let e = match reqid {
            Some(r) => b.network.iter().find(|e| e.id == r)?,
            None => b.network.back()?,
        };
        let mut out = format!(
            "reqid={}\n{} {}\nresource type: {}\nstatus: {}\n",
            e.id,
            e.method,
            e.url,
            e.resource_type,
            status_text(e)
        );
        if let Some(m) = &e.mime_type {
            let _ = writeln!(out, "mime type: {m}");
        }
        let _ = writeln!(out, "request headers: {}", e.request_headers);
        if let Some(h) = &e.response_headers {
            let _ = writeln!(out, "response headers: {h}");
        }
        Some(RequestDetail {
            text: out,
            request_id: e.request_id.to_string(),
            has_post_data: e.has_post_data,
            post_data: e.post_data.as_deref().map(str::to_string),
        })
    }

    // How many tabs are collected and how many entries they hold.
    pub fn stats(&self) -> String {
        let tabs = self.tabs.lock().unwrap();
        let (mut console, mut network) = (0, 0);
        for buf in tabs.values() {
            let b = buf.lock().unwrap();
            console += b.console.len();
            network += b.network.len();
        }
        format!(
            "tabs: {}, console entries: {console}, network entries: {network}",
            tabs.len()
        )
    }
}

// "Showing 1-50 of 120 (page 1 of 3)." followed by one entry per line.
fn page_out<T>(items: &[&T], q: &Query, what: &str, mut line: impl FnMut(&T, &mut String)) -> String {
    let total = items.len();
    if total == 0 {
        return format!("No {what} found.");
    }
    let (start, end, pages) = match q.page_size {
        Some(size) if size > 0 => {
            let start = (q.page_idx * size).min(total);
            (start, (start + size).min(total), total.div_ceil(size))
        }
        _ => (0, total, 1),
    };
    if start >= total {
        return format!("Page {} is past the end: {total} {what} in {pages} pages (pageIdx 0-{}).", q.page_idx + 1, pages - 1);
    }
    let mut out = format!(
        "Showing {}-{} of {total} (page {} of {pages}).\n",
        start + 1,
        end,
        if q.page_size.is_some() { q.page_idx + 1 } else { 1 }
    );
    for e in &items[start..end] {
        line(e, &mut out);
    }
    out
}

fn status_text(e: &NetworkEntry) -> String {
    match (&e.error, e.status) {
        (Some(err), _) => format!("failed: {err}"),
        (None, Some(s)) => s.to_string(),
        (None, None) => "pending".to_string(),
    }
}

fn headers_text(h: &Headers) -> Box<str> {
    truncate(&h.inner().to_string(), HEADERS_CAP)
}

fn stack_text(s: &StackTrace) -> String {
    s.call_frames
        .iter()
        .take(10)
        .map(|f| {
            let name = if f.function_name.is_empty() { "(anonymous)" } else { &f.function_name };
            format!("    at {name} ({}:{}:{})", f.url, f.line_number + 1, f.column_number + 1)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// Responses arrive shortly after their request, so search from the newest end.
fn find<'a>(buf: &'a mut VecDeque<NetworkEntry>, request_id: &str) -> Option<&'a mut NetworkEntry> {
    buf.iter_mut().rev().find(|e| &*e.request_id == request_id)
}

// console.log("a", 1, {x: 2}) -> `a 1 {"x":2}`. Plain strings print without quotes.
// "Uncaught Error: boom" plus its stack.
fn exception_text(d: &ExceptionDetails) -> (String, Option<String>) {
    let desc = d.exception.as_ref().and_then(|e| e.description.clone().or_else(|| e.value.as_ref().map(|v| v.to_string())));
    let mut lines = desc.as_deref().unwrap_or("").lines();
    let first = lines.next().unwrap_or("");
    let text = if first.is_empty() { d.text.clone() } else { format!("{} {first}", d.text) };
    let stack = d.stack_trace.as_ref().map(stack_text).or_else(|| {
        let rest: Vec<&str> = lines.collect();
        (!rest.is_empty()).then(|| rest.join("\n"))
    });
    (text, stack)
}

// Request body from the event's post data entries (base64 bytes).
fn post_data(entries: &Option<Vec<network::PostDataEntry>>) -> Option<Box<str>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let mut bytes = Vec::new();
    for e in entries.iter().flatten() {
        bytes.extend(STANDARD.decode(e.bytes.as_ref()?.as_ref() as &str).ok()?);
    }
    (!bytes.is_empty()).then(|| truncate(&String::from_utf8_lossy(&bytes), BODY_CAP))
}

fn console_text(args: &[RemoteObject]) -> String {
    args.iter()
        .map(|a| match (&a.value, &a.description) {
            (Some(serde_json::Value::String(s)), _) => s.clone(),
            (Some(v), _) => v.to_string(),
            (None, Some(d)) => d.clone(),
            (None, None) => String::new(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_newest_when_full() {
        let mut buf = VecDeque::new();
        for i in 0..5 {
            push_capped(&mut buf, i, 3);
        }
        assert_eq!(buf, VecDeque::from([2, 3, 4]));
    }

    #[test]
    fn truncates_on_char_boundary() {
        assert_eq!(&*truncate("héllo", 2), "hé…");
        assert_eq!(&*truncate("hé", 2), "hé");
    }
}
