// DevTools tools, in a second router merged into the first in BrowserMcp::new.
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use super::{BrowserMcp, err, on};
use crate::browser::EmulateSettings;

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EmulateArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Offline, Slow 3G, Fast 3G, Slow 4G or Fast 4G. Omit to disable throttling.
    network_conditions: Option<String>,
    /// CPU slowdown factor. Omit or 1 to disable.
    cpu_throttling_rate: Option<f64>,
    /// "<latitude>,<longitude>". Omit to clear.
    geolocation: Option<String>,
    /// User agent string. Omit or "" to clear.
    user_agent: Option<String>,
    /// dark, light or auto.
    color_scheme: Option<String>,
    /// forced-colors: active, none or auto.
    forced_colors: Option<String>,
    /// prefers-contrast: more, less, custom, no-preference or auto.
    prefers_contrast: Option<String>,
    /// prefers-reduced-motion: reduce, no-preference or auto.
    prefers_reduced_motion: Option<String>,
    /// '<width>x<height>x<devicePixelRatio>[,mobile][,touch][,landscape]'. Omit to clear.
    viewport: Option<String>,
    /// JSON object of headers added to every request, kept across calls. "" clears them.
    extra_http_headers: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ResizeArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Page width in CSS pixels.
    width: i64,
    /// Page height in CSS pixels.
    height: i64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CssArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Element uid from take_snapshot.
    uid: u32,
    /// Matched rules per page. Default 10.
    page_size: Option<usize>,
    /// Page of rules, 0-based.
    page_idx: Option<usize>,
    /// Extra computed properties to show, e.g. ["position", "z-index"].
    computed_properties: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
pub struct LogpointArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Each "<url>:<line>[:<column>] <expression>", 1-based; url exact or a path suffix.
    /// The full set: missing ones are removed, [] removes all.
    logpoints: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HeapArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Where to save the .heapsnapshot file.
    file_path: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TraceStartArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Reload the page once recording has started (navigate first).
    reload: Option<bool>,
    /// Stop by itself a few seconds after the load.
    auto_stop: Option<bool>,
    /// Bypass the cache on reload, for a cold load.
    ignore_cache: Option<bool>,
    /// Where to save the trace: trace.json, or trace.json.gz for compressed.
    file_path: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TraceStopArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Where to save the trace, overriding the start call's path.
    file_path: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ScreencastArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
    /// Output path: .mov (default, built in) or .mp4 (needs ffmpeg; falls back to .mov).
    file_path: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PageArgs {
    /// Page to act on (id from list_pages). Omit for the selected page. Lets calls on different pages run in parallel.
    #[serde(rename = "pageId")]
    page_id: Option<u32>,
}

#[tool_router(router = devtools_router, vis = "pub(super)")]
impl BrowserMcp {
    /// Emulate network, CPU, location, user agent, color scheme, media features and viewport
    /// on the selected tab. Each call replaces all settings except extraHttpHeaders.
    #[tool]
    async fn emulate(&self, Parameters(a): Parameters<EmulateArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser
                .emulate(EmulateSettings {
                    network_conditions: a.network_conditions,
                    cpu_throttling_rate: a.cpu_throttling_rate,
                    geolocation: a.geolocation,
                    user_agent: a.user_agent,
                    color_scheme: a.color_scheme,
                    forced_colors: a.forced_colors,
                    prefers_contrast: a.prefers_contrast,
                    prefers_reduced_motion: a.prefers_reduced_motion,
                    viewport: a.viewport,
                    extra_http_headers: a.extra_http_headers,
                })
                .await
                .map_err(err)
        })
        .await
    }

    /// Resize the browser window so the page gets the given size (Chrome may enforce a minimum).
    #[tool]
    async fn resize_page(&self, Parameters(a): Parameters<ResizeArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser.resize_page(a.width, a.height).await.map_err(err)
        })
        .await
    }

    /// CSS of an element: inline style, matched rules with @media/@layer, inherited values,
    /// custom properties and computed values.
    #[tool]
    async fn get_css_styles(&self, Parameters(a): Parameters<CssArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser
                .css_styles(
                    a.uid,
                    a.page_size.unwrap_or(10),
                    a.page_idx.unwrap_or(0),
                    &a.computed_properties.unwrap_or_default(),
                )
                .await
                .map_err(err)
        })
        .await
    }

    /// Set the selected tab's logpoints: expressions logged to the console each time a line runs,
    /// without pausing. Read them with list_console_messages; each line starts with "logpoint <url>:<line>:".
    #[tool]
    async fn set_logpoints(&self, Parameters(a): Parameters<LogpointArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser.set_logpoints(&a.logpoints).await.map_err(err)
        })
        .await
    }

    /// Save a heap snapshot of the selected tab, for finding memory leaks in DevTools > Memory.
    #[tool]
    async fn take_heapsnapshot(&self, Parameters(a): Parameters<HeapArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser.heap_snapshot(&a.file_path).await.map_err(err)
        })
        .await
    }

    /// Start a performance trace of the selected tab. With autoStop the trace stops and saves by
    /// itself after the load (do not call performance_stop_trace then). Otherwise call
    /// performance_stop_trace. Returns paint and layout-shift metrics; open the saved file in
    /// DevTools > Performance for the full picture.
    #[tool]
    async fn performance_start_trace(&self, Parameters(a): Parameters<TraceStartArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser
                .trace_start(
                    a.reload.unwrap_or(false),
                    a.auto_stop.unwrap_or(false),
                    a.ignore_cache.unwrap_or(false),
                    a.file_path,
                )
                .await
                .map_err(err)
        })
        .await
    }

    /// Stop a trace started without autoStop, and save it.
    #[tool]
    async fn performance_stop_trace(&self, Parameters(a): Parameters<TraceStopArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser.trace_stop(a.file_path).await.map_err(err)
        })
        .await
    }

    /// Start recording a video of the page at full device-pixel resolution. No external tools needed.
    #[tool]
    async fn screencast_start(&self, Parameters(a): Parameters<ScreencastArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser.screencast_start(a.file_path).await.map_err(err)
        })
        .await
    }

    /// Stop recording and save the video (QuickTime .mov; .mp4 via ffmpeg if asked).
    #[tool]
    async fn screencast_stop(&self, Parameters(a): Parameters<PageArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser.screencast_stop().await.map_err(err)
        })
        .await
    }

    /// Open Chrome's DevTools for the selected tab, in a new tab.
    #[tool]
    async fn open_devtools(&self, Parameters(a): Parameters<PageArgs>) -> Result<String, String> {
        on(a.page_id, async move {
            self.browser.open_devtools().await.map_err(err)
        })
        .await
    }
}
