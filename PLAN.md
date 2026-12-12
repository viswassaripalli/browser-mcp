# browser-mcp — implementation plan

A Rust MCP server that drives an already running Chromium browser (Dia on `:9333`) over the
Chrome DevTools Protocol (CDP). Goal: replace `chrome-devtools-mcp` (Node) for daily use with
flat, small memory.

Dependencies are already in `Cargo.toml`: `rmcp` 3.13 (`server`, `transport-io`, `macros`),
`chromiumoxide` 0.9.1, `tokio` (full), `serde`, `serde_json`, `schemars`, `anyhow`, `futures`,
`tracing`, `tracing-subscriber`. Add `base64` at milestone 4.

Read API source when stuck: `~/.cargo/registry/src/index.crates.io-*/rmcp-3.13.0/tests/test_tool_macros.rs`
and `.../chromiumoxide-0.9.1/src/{browser/mod.rs,page.rs}`.

---

## What a prototype measured (for your target numbers)

| | Rust prototype | Node `chrome-devtools-mcp` 1.16.0 |
|---|---|---|
| Fresh, attached to ~24 Dia tabs | 4.4 MB | 105–136 MB |
| 3 rounds of 12k console logs + 1.2k requests in one tab | 12.9 MB (buffers full: 10k console, 1k network) | ~105–117 MB; its console/network lists came back empty, so it was **not** collecting that tab — not a like-for-like load number |
| Long-running in real use | — | 1.4 GB after 16 days (2.3 GB peak) |

Open question to answer yourself at milestone 8: what does the Node server retain under the same
load once its collectors are attached to the tab, and what does it grow to over days?

---

## Milestone 1 — MCP server that answers (no browser)

**Build:** `main.rs` with `#[tokio::main]`; a `BrowserMcp` struct with a `ToolRouter<Self>` field;
one `#[tool] async fn ping(&self) -> String`; `impl ServerHandler` returning `ServerConfig`.
Serve with `BrowserMcp::new().serve(rmcp::transport::stdio()).await?.waiting().await?`.

**Concepts:** structs + `impl`, attribute macros, `async fn`, `Result` + `?`, `anyhow::Result` in `main`.

**Gotchas**
- stdout **is** the protocol. Any `println!` corrupts it. Logs go to stderr:
  `tracing_subscriber::fmt().with_writer(std::io::stderr)`.
- Write `#[tool_handler(router = self.tool_router)]`, not bare `#[tool_handler]`. Bare compiles but
  ignores your field (watch for "field `tool_router` is never read"), so merged routers vanish.
- `get_info`: `ServerConfig::new(ServerCapabilities::builder().enable_tools().build())`.

**Done when:** piping `initialize` → `notifications/initialized` → `tools/list` lists `ping`.
Write a tiny driver (Python or a Rust integration test) that speaks JSON-RPC over stdin/stdout —
you will reuse it for every milestone and for the benchmark.

## Milestone 2 — Connect to the browser

**Build:** `browser.rs` with `BrowserState { browser: Arc<Mutex<Browser>>, selected: Arc<Mutex<usize>> }`
and `#[derive(Clone)]`. `connect(url)`:
1. `Browser::connect("http://127.0.0.1:9333")` → `(browser, handler)`.
2. `tokio::spawn` a loop that polls `handler.next().await` forever. Nothing works without this.
3. `browser.fetch_targets().await` to learn existing tabs.

Read the URL from `BROWSER_URL`, default `http://127.0.0.1:9333`.

**Concepts:** `Arc`, `tokio::sync::Mutex` vs `std::sync::Mutex`, `move` closures into `tokio::spawn`,
`Send + 'static`.

**Gotchas**
- `fetch_targets` returns **before** pages are registered; `pages()` right after is empty. Wait
  briefly or retry.
- Lock, call, release: `self.browser.lock().await.pages().await?` in one statement, so the guard
  drops at the `;`.

**Done when:** `list_pages` returns index, title and URL of your Dia tabs.

## Milestone 3 — Page selection and navigation

**Tools:** `select_page { index }`, `navigate_page { url }`, `new_page { url? }`, `close_page`.

**Build:** argument structs with `#[derive(Deserialize, JsonSchema)]`, taken as
`Parameters(args): Parameters<SelectPageArgs>`. Doc comments on fields become the schema
descriptions the agent sees. `current()` returns the selected `Page` (a cheap handle) or an error
that says "call list_pages". APIs: `page.goto(url)`, `page.get_title()`, `browser.new_page(url)`,
`page.close()`, `page.target_id()`.

**Concepts:** derive macros, `Option`, destructuring in parameters, iterator `position`/`nth`.

**Gotchas**
- Index-based selection shifts when tabs open or close. Better: store the selected `TargetId`, not
  an index (a good refactor once this works).
- Map errors with one helper: `fn to_mcp(e: anyhow::Error) -> ErrorData`
  (`ErrorData::internal_error(format!("{e:#}"), None)`).

## Milestone 4 — Screenshot and evaluate

**Tools:** `take_screenshot { full_page }`, `evaluate_script { expression }`.

**Build:** `ScreenshotParams::builder().format(CaptureScreenshotFormat::Png).full_page(b).build()`,
then base64 the bytes into `ContentBlock::image(data, "image/png")`.
`page.evaluate(expr).await?.value()` gives `Option<&serde_json::Value>`.

**Concepts:** builder pattern, `Vec<u8>`, `serde_json::Value`, `Option::cloned`.

**Done when:** the screenshot renders in Claude Code and `document.title` evaluates.

## Milestone 5 — Collectors (the memory part)

**Build:** `collectors.rs`.
- `ConsoleEntry { level: Box<str>, text: Box<str> }`,
  `NetworkEntry { request_id, method, url: Box<str>, status: Option<u16>, error: Option<Box<str>> }`.
- `TabBuffers { console: VecDeque<_>, network: VecDeque<_> }` and a generic
  `fn push_capped<T>(buf: &mut VecDeque<T>, item: T, cap: usize)`.
- `Registry = Arc<std::sync::Mutex<HashMap<String, Arc<Mutex<TabBuffers>>>>>`.
- `attach(registry, page)`: insert once per target id, spawn a task that opens four
  `page.event_listener::<T>()` streams (`EventConsoleApiCalled`, `EventRequestWillBeSent`,
  `EventResponseReceived`, `EventLoadingFailed`) and loops on `tokio::select!`. A response or
  failure finds its request by `request_id`, searching from the newest end (`iter_mut().rev()`).
- When any stream returns `None` the tab is gone: remove it from the registry, which drops its buffers.

**Tools:** `list_console_messages { limit }`, `list_network_requests { limit }`, `collector_stats`.

**Concepts:** `VecDeque`, `Box<str>`, generics, `tokio::select!`, `let … else`, `Drop`, why a
`std::sync::Mutex` is fine when never held across `.await`.

**Gotchas**
- Network events are enabled by chromiumoxide's handler; console comes from the Runtime domain.
- Cap long text (char-boundary safe truncate). Store text, not `RemoteObject`s.
- Attach in `new_page` right away, or the first events are lost before a watcher notices the tab.

## Milestone 6 — Which tabs to collect

Start like Node: a watcher task attaches every tab every few seconds. Then try the design choice
that matters most for memory: **collect only for tabs the agent has selected or opened**. Compare
both with `collector_stats` and the footprint.

## Milestone 7 — Input tools

`take_snapshot` (accessibility tree via `Accessibility.getFullAXTree`, give each node a short uid),
`click { uid }`, `fill { uid, value }`, `press_key`, `wait_for { text, timeout }`.
This is the hardest milestone; leave it until the rest is solid.

**Concepts:** calling raw CDP commands via `page.execute(Params)`, `tokio::time::timeout`, enums for
node roles.

## Milestone 8 — Benchmark and switch

1. `cargo build --release`.
2. Driver runs the same load against both servers: 3 rounds of 12k `console.log` + 1.2k `fetch`
   in a fresh `about:blank` tab, then close it. Sample `vmmap --summary <pid>` → "Physical footprint".
   For Node, measure the `node` child under `npx`, and stop only the PIDs your driver started.
3. Run both for a day of real use and compare again.
4. Point Claude Code's MCP config at `target/release/browser-mcp` with `BROWSER_URL=http://127.0.0.1:9333`.

## Out of scope

`lighthouse_audit`, `performance_*` trace insights and `take_heapsnapshot` analysis run DevTools'
own JS; keep the Node server for those, run only when needed.
