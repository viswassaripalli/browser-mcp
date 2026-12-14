// Network.emulateNetworkConditions is marked deprecated in the protocol but
// still works and is what DevTools and puppeteer use.
#![allow(deprecated)]
// DevTools features: emulation, window size, CSS, request bodies, logpoints,
// heap snapshots, performance traces, screencasts, and the DevTools window.
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::browser::{
    Bounds, GetWindowForTargetParams, SetWindowBoundsParams, WindowState,
};
use chromiumoxide::cdp::browser_protocol::css::{
    self, GetComputedStyleForNodeParams, GetMatchedStylesForNodeParams, RuleMatch,
};
use chromiumoxide::cdp::browser_protocol::dom::{self, GetDocumentParams, PushNodesByBackendIdsToFrontendParams};
use chromiumoxide::cdp::browser_protocol::emulation::{
    ClearDeviceMetricsOverrideParams, ClearGeolocationOverrideParams, MediaFeature,
    SetCpuThrottlingRateParams, SetDeviceMetricsOverrideParams, SetEmulatedMediaParams,
    SetGeolocationOverrideParams, SetTouchEmulationEnabledParams, SetUserAgentOverrideParams,
};
use chromiumoxide::cdp::browser_protocol::io::{CloseParams as IoCloseParams, ReadParams};
use chromiumoxide::cdp::browser_protocol::network::{
    EmulateNetworkConditionsParams, GetRequestPostDataParams, GetResponseBodyParams, Headers,
    SetExtraHttpHeadersParams,
};
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, CaptureScreenshotParams, EventScreencastFrame, ScreencastFrameAckParams, StartScreencastFormat, StartScreencastParams,
    StopScreencastParams,
};
use chromiumoxide::cdp::browser_protocol::target::CreateTargetParams;
use chromiumoxide::cdp::browser_protocol::tracing::{
    EndParams, EventTracingComplete, StartParams as TraceStartParams, StartTransferMode,
    StreamCompression, TraceConfig,
};
use chromiumoxide::cdp::js_protocol::debugger::{
    self, BreakpointId, RemoveBreakpointParams, SetBreakpointByUrlParams,
};
use chromiumoxide::cdp::js_protocol::heap_profiler::{
    self, EventAddHeapSnapshotChunk, TakeHeapSnapshotParams,
};
use chromiumoxide::listeners::EventStream;
use futures::StreamExt;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use super::BrowserState;

#[derive(Clone, Default)]
pub struct State {
    // target id -> breakpoints that implement its logpoints
    logpoints: Arc<Mutex<HashMap<String, Vec<BreakpointId>>>>,
    trace: Arc<Mutex<Option<Trace>>>,
    screencast: Arc<Mutex<Option<Screencast>>>,
}

struct Trace {
    page: Page,
    done: EventStream<EventTracingComplete>,
    file: PathBuf,
}

struct Screencast {
    page: Page,
    task: JoinHandle<()>,
    // (frame file, Chrome's capture time in seconds), in order.
    frames: Arc<std::sync::Mutex<Vec<(PathBuf, f64)>>>,
    dir: PathBuf,
    file: PathBuf,
}

/// emulate's settings, in the same string forms as chrome-devtools-mcp.
#[derive(Default)]
pub struct EmulateSettings {
    pub network_conditions: Option<String>,
    pub cpu_throttling_rate: Option<f64>,
    pub geolocation: Option<String>,
    pub user_agent: Option<String>,
    pub color_scheme: Option<String>,
    pub forced_colors: Option<String>,
    pub prefers_contrast: Option<String>,
    pub prefers_reduced_motion: Option<String>,
    pub viewport: Option<String>,
    pub extra_http_headers: Option<String>,
}

// Chrome's trace categories for a DevTools-style performance recording.
const TRACE_CATEGORIES: &[&str] = &[
    "devtools.timeline",
    "v8.execute",
    "disabled-by-default-devtools.timeline",
    "disabled-by-default-devtools.timeline.frame",
    "toplevel",
    "blink.console",
    "blink.user_timing",
    "latencyInfo",
    "disabled-by-default-devtools.timeline.stack",
    "disabled-by-default-v8.cpu_profiler",
    "disabled-by-default-devtools.screenshot",
    "loading",
];

impl BrowserState {
    // Each call replaces every setting (except extra headers, kept until changed).
    pub async fn emulate(&self, s: EmulateSettings) -> anyhow::Result<String> {
        let page = self.current().await?;
        let mut done = Vec::new();

        // Network: (latency ms, download B/s, upload B/s), as Chrome DevTools' presets.
        let net = match s.network_conditions.as_deref() {
            None => (false, 0.0, -1.0, -1.0),
            Some("Offline") => (true, 0.0, 0.0, 0.0),
            Some("Slow 3G") => (false, 2000.0, 500_000.0 / 8.0 * 0.8, 500_000.0 / 8.0 * 0.8),
            Some("Fast 3G") | Some("Slow 4G") => (false, 562.5, 1_600_000.0 / 8.0 * 0.9, 750_000.0 / 8.0 * 0.9),
            Some("Fast 4G") => (false, 165.0, 9_000_000.0 / 8.0 * 0.9, 1_500_000.0 / 8.0 * 0.9),
            Some(other) => anyhow::bail!("unknown networkConditions {other:?}"),
        };
        page.execute(EmulateNetworkConditionsParams::new(net.0, net.1, net.2, net.3)).await?;
        if let Some(n) = &s.network_conditions {
            done.push(format!("network {n}"));
        }

        let rate = s.cpu_throttling_rate.unwrap_or(1.0).max(1.0);
        page.execute(SetCpuThrottlingRateParams::new(rate)).await?;
        if rate > 1.0 {
            done.push(format!("cpu {rate}x slower"));
        }

        match s.geolocation.as_deref().filter(|g| !g.is_empty()) {
            Some(g) => {
                let (lat, lon) = g
                    .split_once(',')
                    .and_then(|(a, b)| Some((a.trim().parse::<f64>().ok()?, b.trim().parse::<f64>().ok()?)))
                    .filter(|(a, b)| (-90.0..=90.0).contains(a) && (-180.0..=180.0).contains(b))
                    .ok_or_else(|| anyhow::anyhow!("geolocation must be '<latitude>,<longitude>'"))?;
                let mut p = SetGeolocationOverrideParams::default();
                p.latitude = Some(lat);
                p.longitude = Some(lon);
                p.accuracy = Some(1.0);
                page.execute(p).await?;
                done.push(format!("geolocation {lat},{lon}"));
            }
            None => {
                page.execute(ClearGeolocationOverrideParams::default()).await?;
            }
        }

        // An empty user agent restores the browser's own.
        let ua = s.user_agent.clone().unwrap_or_default();
        page.execute(SetUserAgentOverrideParams::new(ua.clone())).await?;
        if !ua.is_empty() {
            done.push("user agent".into());
        }

        // CSS media features: "" resets one to the real value.
        let feature = |name: &str, v: &Option<String>| MediaFeature {
            name: name.into(),
            value: v.clone().filter(|v| v != "auto").unwrap_or_default(),
        };
        let features = vec![
            feature("prefers-color-scheme", &s.color_scheme),
            feature("forced-colors", &s.forced_colors),
            feature("prefers-contrast", &s.prefers_contrast),
            feature("prefers-reduced-motion", &s.prefers_reduced_motion),
        ];
        for f in features.iter().filter(|f| !f.value.is_empty()) {
            done.push(format!("{}: {}", f.name, f.value));
        }
        let mut media = SetEmulatedMediaParams::default();
        media.features = Some(features);
        page.execute(media).await?;

        match s.viewport.as_deref().filter(|v| !v.is_empty()) {
            Some(v) => {
                let (w, h, dpr, mobile, touch, landscape) = parse_viewport(v)?;
                let (w, h) = if landscape { (w.max(h), w.min(h)) } else { (w, h) };
                page.execute(SetDeviceMetricsOverrideParams::new(w, h, dpr, mobile)).await?;
                page.execute(SetTouchEmulationEnabledParams::new(touch)).await?;
                done.push(format!("viewport {w}x{h}x{dpr}{}{}", if mobile { " mobile" } else { "" }, if touch { " touch" } else { "" }));
            }
            None => {
                page.execute(ClearDeviceMetricsOverrideParams::default()).await?;
                page.execute(SetTouchEmulationEnabledParams::new(false)).await?;
            }
        }

        if let Some(h) = &s.extra_http_headers {
            let headers: serde_json::Value = if h.trim().is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_str(h).map_err(|e| anyhow::anyhow!("extraHttpHeaders must be a JSON object: {e}"))?
            };
            let n = headers.as_object().map_or(0, |o| o.len());
            page.execute(SetExtraHttpHeadersParams::new(Headers::new(headers))).await?;
            done.push(if n == 0 { "extra headers cleared".into() } else { format!("{n} extra headers") });
        }

        Ok(if done.is_empty() { "all emulation cleared".into() } else { format!("emulating: {}", done.join(", ")) })
    }

    // Size the window so the page itself gets width x height.
    pub async fn resize_page(&self, width: i64, height: i64) -> anyhow::Result<String> {
        let page = self.current().await?;
        let browser = self.browser.lock().await;
        let mut get = GetWindowForTargetParams::default();
        get.target_id = Some(page.target_id().clone());
        let win = browser.execute(get).await?.result.clone();
        let normal = Bounds { window_state: Some(WindowState::Normal), ..Default::default() };
        browser.execute(SetWindowBoundsParams::new(win.window_id.clone(), normal)).await?;
        // Window chrome (tabs, toolbar, borders) = outer size - page size.
        let frame: [i64; 2] = page
            .evaluate("[outerWidth - innerWidth, outerHeight - innerHeight]")
            .await?
            .into_value()?;
        let bounds = Bounds {
            width: Some(width + frame[0]),
            height: Some(height + frame[1]),
            ..Default::default()
        };
        browser.execute(SetWindowBoundsParams::new(win.window_id, bounds)).await?;
        drop(browser);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let got: [i64; 2] = page.evaluate("[innerWidth, innerHeight]").await?.into_value()?;
        if (got[0] - width).abs() > 20 || (got[1] - height).abs() > 20 {
            let state = win.bounds.window_state.as_ref().map_or("unknown", |s| s.as_ref());
            anyhow::bail!(
                "the browser kept the page at {}x{} (window state was {state}). \
                 Exit full screen, or use emulate viewport to size the page instead.",
                got[0],
                got[1]
            );
        }
        Ok(format!("page is now {}x{}", got[0], got[1]))
    }

    pub async fn css_styles(
        &self,
        uid: u32,
        page_size: usize,
        page_idx: usize,
        extra_props: &[String],
    ) -> anyhow::Result<String> {
        // Text node -> its element.
        let backend = self
            .element_backend(uid, "function() { return this.nodeType === 1 ? this : this.parentElement; }")
            .await?;
        let page = self.current().await?;
        page.execute(dom::EnableParams::default()).await?;
        page.execute(css::EnableParams::default()).await?;
        page.execute(GetDocumentParams::builder().depth(0).build()).await?; // gives nodes ids
        let ids = page
            .execute(PushNodesByBackendIdsToFrontendParams::new(vec![backend]))
            .await?;
        let node_id = *ids.result.node_ids.first().ok_or_else(|| anyhow::anyhow!("uid {uid} is gone"))?;
        let matched = page.execute(GetMatchedStylesForNodeParams::new(node_id)).await?.result.clone();
        let computed = page.execute(GetComputedStyleForNodeParams::new(node_id)).await?.result.clone();

        let mut out = String::new();
        let mut used: Vec<String> = extra_props.to_vec();
        if let Some(inline) = &matched.inline_style {
            let props: Vec<_> = inline.css_properties.iter().filter(|p| !p.value.is_empty()).collect();
            if !props.is_empty() {
                out.push_str("## Inline style (element.style)\n");
                for p in props {
                    let _ = writeln!(out, "  {}: {}", p.name, p.value);
                    used.push(p.name.clone());
                }
            }
        }
        // Most specific rule first, like the Styles panel.
        let rules: Vec<&RuleMatch> = matched.matched_css_rules.iter().flatten().rev().collect();
        let start = (page_idx * page_size).min(rules.len());
        let end = (start + page_size).min(rules.len());
        let _ = writeln!(
            out,
            "## Matched rules {}-{} of {} (page {} of {})",
            if rules.is_empty() { 0 } else { start + 1 },
            end,
            rules.len(),
            page_idx + 1,
            rules.len().div_ceil(page_size.max(1)).max(1)
        );
        for m in &rules[start..end] {
            write_rule(&mut out, m, "  ");
        }
        for m in &rules {
            used.extend(m.rule.style.css_properties.iter().map(|p| p.name.clone()));
        }
        if let Some(inherited) = &matched.inherited {
            let n: usize = inherited.iter().map(|i| i.matched_css_rules.len()).sum();
            if n > 0 {
                let _ = writeln!(out, "## Inherited: {n} rules from {} ancestors", inherited.len());
                for (depth, entry) in inherited.iter().enumerate() {
                    for m in entry.matched_css_rules.iter().rev().take(3) {
                        let inheritable: Vec<_> = m.rule.style.css_properties.iter().filter(|p| is_inherited(&p.name)).collect();
                        if !inheritable.is_empty() {
                            let _ = writeln!(out, "  from ancestor {}: {}", depth + 1, m.rule.selector_list.text);
                            for p in inheritable {
                                let _ = writeln!(out, "    {}: {}", p.name, p.value);
                                used.push(p.name.clone());
                            }
                        }
                    }
                }
            }
        }
        out.push_str("## Computed (properties set above or requested)\n");
        for p in &computed.computed_style {
            if used.iter().any(|u| u == &p.name) || p.name.starts_with("--") {
                let _ = writeln!(out, "  {}: {}", p.name, p.value);
            }
        }
        Ok(out)
    }

    // Full detail of a collected request, with bodies fetched from Chrome.
    pub async fn network_get(
        &self,
        reqid: Option<u32>,
        request_file: Option<&str>,
        response_file: Option<&str>,
    ) -> anyhow::Result<String> {
        let id = self.selected_id().await?;
        let d = self
            .collectors
            .network_get(&id, reqid)
            .ok_or_else(|| anyhow::anyhow!("no such request; call list_network_requests"))?;
        let mut out = d.text;
        let page = self.current().await?;
        let rid = chromiumoxide::cdp::browser_protocol::network::RequestId::new(d.request_id);
        if d.has_post_data {
            // Chrome's copy is complete but gone after a navigation; ours is
            // kept from the request event (capped at 10,000 chars).
            match page.execute(GetRequestPostDataParams::new(rid.clone())).await {
                Ok(r) => out.push_str(&body_out("request body", r.result.post_data.as_bytes(), request_file)?),
                Err(_) => match &d.post_data {
                    Some(body) => out.push_str(&body_out("request body", body.as_bytes(), request_file)?),
                    None => out.push_str("request body: not kept by Chrome\n"),
                },
            }
        }
        match page.execute(GetResponseBodyParams::new(rid)).await {
            Ok(r) => {
                let bytes = if r.result.base64_encoded {
                    STANDARD.decode(&r.result.body)?
                } else {
                    r.result.body.clone().into_bytes()
                };
                out.push_str(&body_out("response body", &bytes, response_file)?);
            }
            Err(_) => out.push_str("response body: not kept by Chrome (the page never read it, it was evicted, or there is none)\n"),
        }
        Ok(out)
    }

    // Replace this tab's logpoints. Each is "<url>:<line>[:<column>] <expression>",
    // 1-based, url exact or a path suffix. They log without pausing the page.
    pub async fn set_logpoints(&self, specs: &[String]) -> anyhow::Result<String> {
        let page = self.current().await?;
        let tab = self.selected_id().await?;
        page.execute(debugger::EnableParams::default()).await?;
        let mut all = self.devtools.logpoints.lock().await;
        for id in all.remove(&tab).unwrap_or_default() {
            let _ = page.execute(RemoveBreakpointParams::new(id)).await;
        }
        let mut ids = Vec::new();
        let mut out = String::new();
        for spec in specs {
            let (loc, expr) = spec
                .split_once(' ')
                .ok_or_else(|| anyhow::anyhow!("{spec:?}: expected '<url>:<line>[:<column>] <expression>'"))?;
            let (url, line, col) = parse_location(loc).ok_or_else(|| anyhow::anyhow!("{spec:?}: bad location"))?;
            let mut p = SetBreakpointByUrlParams::new(line - 1);
            p.url_regex = Some(format!("(^|[/\\\\]){}$", regex_escape(url)));
            p.column_number = col.map(|c| c - 1);
            // A condition that logs and returns false never pauses.
            let label = serde_json::Value::from(format!("logpoint {loc}:"));
            p.condition = Some(format!("console.log({label}, {expr}), false"));
            let r = page.execute(p).await?;
            let _ = writeln!(out, "{spec} -> {} location(s)", r.result.locations.len());
            ids.push(r.result.breakpoint_id.clone());
        }
        let n = ids.len();
        all.insert(tab, ids);
        Ok(if n == 0 { "all logpoints removed".into() } else { out })
    }

    pub async fn heap_snapshot(&self, file: &str) -> anyhow::Result<String> {
        let page = self.current().await?;
        page.execute(heap_profiler::EnableParams::default()).await?;
        let mut chunks = page.event_listener::<EventAddHeapSnapshotChunk>().await?;
        let path = PathBuf::from(file);
        let mut f = std::fs::File::create(&path)?;
        let mut size = 0usize;
        let take = page.execute(TakeHeapSnapshotParams::default());
        tokio::pin!(take);
        let mut taken = false;
        loop {
            // Chunks stream in while the snapshot is taken; drain them until quiet.
            let next = if taken {
                match tokio::time::timeout(Duration::from_millis(500), chunks.next()).await {
                    Ok(c) => c,
                    Err(_) => break,
                }
            } else {
                tokio::select! {
                    r = &mut take => { r?; taken = true; continue; }
                    c = chunks.next() => c,
                }
            };
            let Some(c) = next else { break };
            std::io::Write::write_all(&mut f, c.chunk.as_bytes())?;
            size += c.chunk.len();
        }
        Ok(format!("heap snapshot saved to {} ({:.1} MB). Open it in DevTools > Memory.", path.display(), size as f64 / 1e6))
    }

    pub async fn trace_start(&self, reload: bool, auto_stop: bool, ignore_cache: bool, file: Option<String>) -> anyhow::Result<String> {
        let mut slot = self.devtools.trace.lock().await;
        if slot.is_some() {
            anyhow::bail!("a trace is already recording; call performance_stop_trace");
        }
        let page = self.current().await?;
        let file = PathBuf::from(file.unwrap_or_else(|| temp_file("trace", "json")));
        let gzip = file.extension().is_some_and(|e| e == "gz");
        let done = page.event_listener::<EventTracingComplete>().await?;
        let config = TraceConfig {
            included_categories: Some(TRACE_CATEGORIES.iter().map(|s| s.to_string()).collect()),
            excluded_categories: Some(vec!["*".into()]),
            ..Default::default()
        };
        let mut start = TraceStartParams::default();
        start.transfer_mode = Some(StartTransferMode::ReturnAsStream);
        start.trace_config = Some(config);
        if gzip {
            start.stream_compression = Some(StreamCompression::Gzip);
        }
        page.execute(start).await?;
        *slot = Some(Trace { page: page.clone(), done, file });
        drop(slot);
        if reload {
            let mut p = chromiumoxide::cdp::browser_protocol::page::ReloadParams::default();
            p.ignore_cache = Some(ignore_cache);
            page.execute(p).await?;
            let _ = tokio::time::timeout(super::DEFAULT_TIMEOUT, page.wait_for_navigation()).await;
        }
        if auto_stop {
            tokio::time::sleep(Duration::from_secs(3)).await; // let late work finish
            return self.trace_stop(None).await;
        }
        Ok("recording; call performance_stop_trace to finish".into())
    }

    pub async fn trace_stop(&self, file: Option<String>) -> anyhow::Result<String> {
        let mut t = self
            .devtools
            .trace
            .lock()
            .await
            .take()
            .ok_or_else(|| anyhow::anyhow!("no trace is recording; call performance_start_trace"))?;
        if let Some(f) = file {
            t.file = PathBuf::from(f);
        }
        t.page.execute(EndParams::default()).await?;
        let ev = tokio::time::timeout(Duration::from_secs(60), t.done.next())
            .await
            .map_err(|_| anyhow::anyhow!("Chrome did not finish the trace"))?
            .ok_or_else(|| anyhow::anyhow!("tab closed while tracing"))?;
        let handle = ev.stream.clone().ok_or_else(|| anyhow::anyhow!("trace has no data stream"))?;
        let mut data = Vec::new();
        loop {
            let r = t.page.execute(ReadParams::new(handle.clone())).await?;
            if r.result.base64_encoded == Some(true) {
                data.extend(STANDARD.decode(&r.result.data)?);
            } else {
                data.extend(r.result.data.as_bytes());
            }
            if r.result.eof {
                break;
            }
        }
        let _ = t.page.execute(IoCloseParams::new(handle)).await;
        std::fs::write(&t.file, &data)?;
        let mut out = format!(
            "trace saved to {} ({:.1} MB). Open it in DevTools > Performance for details.\n",
            t.file.display(),
            data.len() as f64 / 1e6
        );
        if let Ok(trace) = serde_json::from_slice::<serde_json::Value>(&data) {
            out.push_str(&web_vitals(&trace));
        }
        Ok(out)
    }

    pub async fn screencast_start(&self, file: Option<String>) -> anyhow::Result<String> {
        let mut slot = self.devtools.screencast.lock().await;
        if slot.is_some() {
            anyhow::bail!("a screencast is already recording; call screencast_stop");
        }
        let page = self.current().await?;
        let file = PathBuf::from(file.unwrap_or_else(|| temp_file("screencast", "mov")));
        let dir = std::env::temp_dir().join(format!("browser-mcp-frames-{}-{}", std::process::id(), self.page_id(page.target_id())));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let mut frames_in = page.event_listener::<EventScreencastFrame>().await?;
        let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (list, p, d) = (frames.clone(), page.clone(), dir.clone());
        let task = tokio::spawn(async move {
            let save = |bytes: Vec<u8>| {
                let n = list.lock().unwrap().len();
                let path = d.join(format!("frame_{n:06}.jpg"));
                if std::fs::write(&path, bytes).is_ok() {
                    // Local receive time: same clock as the stop time.
                    list.lock().unwrap().push((path, now_secs()));
                }
            };
            // Chrome sends screencast frames only for tabs on screen. When none
            // came for 300ms (background tab, or nothing repainting), take a
            // screenshot instead, which works in the background too.
            let mut tick = tokio::time::interval(Duration::from_millis(100));
            let mut last = Instant::now();
            loop {
                tokio::select! {
                    f = frames_in.next() => {
                        let Some(f) = f else { break };
                        if let Ok(bytes) = STANDARD.decode(f.data.as_ref() as &str) {
                            save(bytes);
                            last = Instant::now();
                        }
                        // Chrome sends the next frame only after an ack.
                        let _ = p.execute(ScreencastFrameAckParams::new(f.session_id)).await;
                    }
                    _ = tick.tick() => {
                        if last.elapsed() < Duration::from_millis(300) {
                            continue;
                        }
                        let shot = CaptureScreenshotParams::builder()
                            .format(CaptureScreenshotFormat::Jpeg)
                            .quality(85)
                            .build();
                        if let Ok(r) = p.execute(shot).await {
                            if let Ok(bytes) = STANDARD.decode(AsRef::<str>::as_ref(&r.result.data)) {
                                save(bytes);
                            }
                        }
                    }
                }
            }
        });
        // Full device-pixel resolution (Retina: 2x the CSS size).
        let [w, h]: [f64; 2] = page
            .evaluate("[innerWidth * devicePixelRatio, innerHeight * devicePixelRatio]")
            .await?
            .into_value()?;
        let mut start = StartScreencastParams::default();
        start.format = Some(StartScreencastFormat::Jpeg);
        start.quality = Some(85);
        start.max_width = Some(w.round() as i64);
        start.max_height = Some(h.round() as i64);
        page.execute(start).await?;
        *slot = Some(Screencast { page, task, frames, dir, file });
        Ok(format!("recording at {}x{}; call screencast_stop to save the video", w.round(), h.round()))
    }

    pub async fn screencast_stop(&self) -> anyhow::Result<String> {
        let s = self
            .devtools
            .screencast
            .lock()
            .await
            .take()
            .ok_or_else(|| anyhow::anyhow!("no screencast is recording; call screencast_start"))?;
        let _ = s.page.execute(StopScreencastParams::default()).await;
        let stopped = now_secs();
        tokio::time::sleep(Duration::from_millis(300)).await;
        s.task.abort();
        let frames = std::mem::take(&mut *s.frames.lock().unwrap());
        if frames.is_empty() {
            anyhow::bail!("no frames were captured");
        }
        // Each frame shows until the next one; the last until recording stopped.
        let timed: Vec<(PathBuf, u32)> = frames
            .iter()
            .enumerate()
            .map(|(i, (path, ts))| {
                let next = frames.get(i + 1).map_or(stopped.max(*ts + 0.1), |f| f.1);
                (path.clone(), ((next - ts) * 1000.0).round().clamp(1.0, 60_000.0) as u32)
            })
            .collect();
        let (w, h) = crate::mov::jpeg_size(&std::fs::read(&timed[0].0)?)
            .ok_or_else(|| anyhow::anyhow!("could not read the frame size"))?;
        let n = timed.len();
        let secs: u32 = timed.iter().map(|f| f.1).sum::<u32>() / 1000;

        // .mp4 if asked and ffmpeg exists; otherwise the built-in .mov writer.
        let mut file = s.file.clone();
        if file.extension().is_some_and(|e| e == "mp4") {
            let list = s.dir.join("frames.txt");
            let mut txt = String::new();
            for (p, ms) in &timed {
                let _ = writeln!(txt, "file '{}'\nduration {:.3}", p.display(), f64::from(*ms) / 1000.0);
            }
            std::fs::write(&list, txt)?;
            let ok = tokio::process::Command::new("ffmpeg")
                .args(["-y", "-loglevel", "error", "-f", "concat", "-safe", "0", "-i"])
                .arg(&list)
                .args(["-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2", "-pix_fmt", "yuv420p", "-fps_mode", "vfr"])
                .arg(&file)
                .status()
                .await
                .is_ok_and(|st| st.success());
            if ok {
                let _ = std::fs::remove_dir_all(&s.dir);
                return Ok(format!("video saved to {} ({n} frames, {secs}s, {w}x{h})", file.display()));
            }
            file.set_extension("mov");
        }
        crate::mov::write(&file, &timed, w, h)?;
        let _ = std::fs::remove_dir_all(&s.dir);
        Ok(format!("video saved to {} ({n} frames, {secs}s, {w}x{h})", file.display()))
    }

    // Open Chrome's DevTools for the selected tab in a new tab (not selected).
    pub async fn open_devtools(&self) -> anyhow::Result<String> {
        let page = self.current().await?;
        let host = self.url.split("://").nth(1).unwrap_or(&self.url);
        let url = format!(
            "{}/devtools/inspector.html?ws={host}/devtools/page/{}",
            self.url,
            page.target_id().inner()
        );
        self.browser.lock().await.new_page(CreateTargetParams::new(url.clone())).await?;
        Ok(format!("opened DevTools in a new tab: {url}"))
    }
}

fn write_rule(out: &mut String, m: &RuleMatch, indent: &str) {
    let r = &m.rule;
    let mut context = Vec::new();
    for media in r.media.iter().flatten() {
        context.push(format!("@media {}", media.text));
    }
    for layer in r.layers.iter().flatten() {
        context.push(format!("@layer {}", layer.text));
    }
    let origin = r.origin.as_ref();
    let _ = writeln!(
        out,
        "{indent}{} {{{}{}",
        r.selector_list.text,
        if origin == "regular" { String::new() } else { format!("  /* {origin} */") },
        if context.is_empty() { String::new() } else { format!("  /* {} */", context.join(" ")) }
    );
    for p in r.style.css_properties.iter().filter(|p| p.range.is_some() || origin != "regular") {
        let imp = if p.important == Some(true) { " !important" } else { "" };
        let _ = writeln!(out, "{indent}  {}: {}{imp};", p.name, p.value);
    }
    let _ = writeln!(out, "{indent}}}");
}

fn is_inherited(name: &str) -> bool {
    name.starts_with("--")
        || name.starts_with("font")
        || name.starts_with("text-")
        || matches!(name, "color" | "line-height" | "letter-spacing" | "word-spacing" | "white-space" | "visibility" | "cursor" | "direction" | "list-style" | "quotes")
}

// Body inline (up to 10k chars of text) or saved to a file.
fn body_out(label: &str, bytes: &[u8], file: Option<&str>) -> anyhow::Result<String> {
    if let Some(f) = file {
        std::fs::write(f, bytes)?;
        return Ok(format!("{label}: saved to {f} ({} bytes)\n", bytes.len()));
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            let shown: String = text.chars().take(10_000).collect();
            let more = if shown.len() < text.len() { "\n… (truncated; pass a file path for all of it)" } else { "" };
            Ok(format!("{label}:\n{shown}{more}\n"))
        }
        Err(_) => Ok(format!("{label}: binary, {} bytes (pass a file path to save it)\n", bytes.len())),
    }
}

fn parse_viewport(v: &str) -> anyhow::Result<(i64, i64, f64, bool, bool, bool)> {
    let mut parts = v.split(',').map(str::trim);
    let size = parts.next().unwrap_or_default();
    let dims: Vec<&str> = size.split('x').collect();
    let bad = || anyhow::anyhow!("viewport must be '<width>x<height>x<devicePixelRatio>[,mobile][,touch][,landscape]'");
    let w = dims.first().and_then(|s| s.parse().ok()).ok_or_else(bad)?;
    let h = dims.get(1).and_then(|s| s.parse().ok()).ok_or_else(bad)?;
    let dpr = dims.get(2).map_or(Ok(1.0), |s| s.parse()).map_err(|_| bad())?;
    let flags: Vec<&str> = parts.collect();
    Ok((w, h, dpr, flags.contains(&"mobile"), flags.contains(&"touch"), flags.contains(&"landscape")))
}

// "https://x.com/app.js:12:5" -> ("https://x.com/app.js", 12, Some(5)).
fn parse_location(loc: &str) -> Option<(&str, i64, Option<i64>)> {
    let (rest, last) = loc.rsplit_once(':')?;
    let last: i64 = last.parse().ok()?;
    if let Some((url, line)) = rest.rsplit_once(':') {
        if let Ok(line) = line.parse::<i64>() {
            return Some((url, line, Some(last)));
        }
    }
    Some((rest, last, None))
}

fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if r"\.+*?()|[]{}^$/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}

fn temp_file(stem: &str, ext: &str) -> String {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    std::env::temp_dir().join(format!("{stem}-{ts}.{ext}")).display().to_string()
}

// First paint, LCP and CLS from the trace's own events (load traces only).
fn web_vitals(trace: &serde_json::Value) -> String {
    let events = trace
        .get("traceEvents")
        .or(Some(trace))
        .and_then(|e| e.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    let ts = |name: &str| -> Vec<f64> {
        events
            .iter()
            .filter(|e| e["name"] == name)
            .filter_map(|e| e["ts"].as_f64())
            .collect()
    };
    let nav = ts("navigationStart").into_iter().reduce(f64::max);
    let mut out = String::new();
    if let Some(nav) = nav {
        let ms = |t: f64| (t - nav) / 1000.0;
        if let Some(fcp) = ts("firstContentfulPaint").into_iter().filter(|t| *t >= nav).reduce(f64::min) {
            let _ = writeln!(out, "first contentful paint: {:.0} ms", ms(fcp));
        }
        if let Some(lcp) = ts("largestContentfulPaint::Candidate").into_iter().filter(|t| *t >= nav).reduce(f64::max) {
            let _ = writeln!(out, "largest contentful paint: {:.0} ms", ms(lcp));
        }
    }
    let cls: f64 = events
        .iter()
        .filter(|e| e["name"] == "LayoutShift" && e["args"]["data"]["had_recent_input"] != true)
        .filter_map(|e| e["args"]["data"]["weighted_score_delta"].as_f64())
        .sum();
    let _ = writeln!(out, "cumulative layout shift: {:.3}", cls.max(0.0));
    let _ = writeln!(out, "{} trace events", events.len());
    out
}

