# browser-mcp

An MCP server, written in Rust, that lets an AI agent drive a Chromium browser you already have open (Chrome, Dia, Edge, Brave…) over the Chrome DevTools Protocol.

It is a rewrite of the Node [`chrome-devtools-mcp`](https://github.com/ChromeDevTools/chrome-devtools-mcp), with the same tool names and arguments, so it drops into an existing MCP config.

## How it differs from the Node version

### Memory

Measured with `bench/bench.py`, physical footprint from macOS `vmmap`. Each round loads 12,000 console lines and 1,200 network requests into one tab.

| Stage      | Rust (MB) | Node (MB) |
|------------|----------:|----------:|
| Fresh      |       6.2 |      54.8 |
| Round 1    |      22.1 |     264.7 |
| Round 2    |      24.4 |     306.4 |
| Round 3    |      24.7 |     301.1 |
| Tab closed |      24.7 |     287.3 |

Rust uses about 12× less memory and stays flat. In long sessions the Node server has been seen at about 1.5 GB.

Why:

- **No runtime:** one native binary. There is no V8 heap, no garbage collector and no `npx` wrapper process.
- **No Puppeteer object graph:** the server sends raw CDP messages through `chromiumoxide`. It does not keep a JS mirror of every frame, request and handle.
- **Capped buffers:** each tab keeps at most 10,000 console messages and 1,000 requests, plus requests from the last 3 navigations. Long text is cut and marked with `…`. A closed tab's buffers are freed.

### What Rust itself adds

Some of the gain is design (raw CDP, capped buffers), which a leaner Node server could also copy. These parts come from the language:

- **Memory freed at once, no GC.** Ownership frees a value when its owner goes out of scope. A closed tab's buffers drop immediately; in Node they wait for the garbage collector, and the heap rarely shrinks back. No GC also means no pauses and no heap headroom.
- **Compact data.** A console entry is a struct holding `Box<str>` (pointer and length). It is not a JS object with hidden classes, property maps and UTF-16 strings. 10,000 entries cost about their text size.
- **Cheap concurrency.** Each tab's event listener is a tokio task of a few KB. Parallel tool calls on different pages run on a multi-threaded runtime. Node runs every call on one event loop.
- **Data races caught at compile time.** Shared state (`Arc<Mutex<…>>` for selection, uids and page ids) must be locked before use. The compiler refuses code that shares mutable state across tasks without one. That made the parallel `pageId` support safe to add.
- **Per-call context without plumbing.** A `tokio::task_local!` carries the call's `pageId` through every helper, so concurrent calls never see each other's page.
- **Errors as values.** Every CDP call returns `Result`, and `?` passes failures up with context. A failed call becomes an MCP error (`isError`), not an unhandled promise rejection or a hang.
- **Typed tool arguments.** `serde` and `schemars` derive the argument parsing and the JSON Schema from one struct, so a wrong field type is rejected before any code runs.
- **One static binary.** About 6 MB resident at start, instant startup, no `node_modules`, and no version drift from `npx`.

### Behaviour

| | Node `chrome-devtools-mcp` | Rust `browser-mcp` |
|---|---|---|
| Parallel calls | One page is "selected"; calls go to it | Every page tool takes an optional `pageId`. Calls on different pages run in parallel |
| Background work | New pages come to the front and steal focus | `new_page` opens a background tab by default. Clicks, typing, drag and screenshots work on a tab you are not looking at (via focus emulation), so you keep working in your own tab |
| Screencast | Needs `ffmpeg` | Writes `.mov` (MJPEG) itself. `.mp4` if `ffmpeg` is installed. Falls back to screenshots for hidden tabs, which produce no screencast frames |
| Failed navigation | Waits for the timeout | Fails at once with the network error (`net::ERR_CONNECTION_REFUSED`, invalid URL…) and reports the real final URL |
| Failed `new_page` | Leaves a blank tab selected | Closes the tab and restores the previous selection |
| Uncaught errors | Collected | Collected, including unhandled promise rejections, with stack |
| Request bodies | Lost once Chrome evicts them | Kept from the request event, so still readable after navigating away |
| Snapshots | Includes iframes | Same-origin iframes inline, with clickable uids. Cross-origin iframes show a placeholder |
| Element state | Mostly in the snapshot | Snapshot shows checked, disabled, focused, expanded, invalid and more. Clicking a disabled element is an error, not "clicked" |
| macOS shortcuts | `Meta+A` may not select all | `Meta+A/C/V/X/Z` mapped to Chrome's editing commands |
| Startup | `npx` download and Node start | Instant: binary already built |

### Tools

34 tools:

- **Pages:** `list_pages`, `select_page`, `new_page`, `close_page`, `navigate_page`, `wait_for`, `handle_dialog`
- **Input:** `take_snapshot`, `click`, `hover`, `drag`, `fill`, `fill_form`, `type_text`, `press_key`, `upload_file`
- **Inspection:** `take_screenshot`, `evaluate_script`, `list_console_messages`, `get_console_message`, `list_network_requests`, `get_network_request`, `get_css_styles`
- **Devtools:** `emulate`, `resize_page`, `set_logpoints`, `take_heapsnapshot`, `performance_start_trace`, `performance_stop_trace`, `screencast_start`, `screencast_stop`, `open_devtools`
- **Diagnostics:** `ping`, `collector_stats`

Not ported: `lighthouse_audit`, `performance_analyze_insight` and the DevTools comment tools (`get_devtools_comments`, `resolve_devtools_comment`, `reveal_in_devtools`). The trace tool reports Core Web Vitals instead.

## Setup

1. Start your browser with a debugging port:

   ```sh
   open -a "Google Chrome" --args --remote-debugging-port=9333
   ```

2. Build the server:

   ```sh
   cargo build --release
   ```

3. Add it to your MCP client, for example in `~/.claude.json`:

   ```json
   "mcpServers": {
     "chrome-devtools": {
       "command": "/path/to/browser-mcp/target/release/browser-mcp",
       "env": { "BROWSER_URL": "http://127.0.0.1:9333" }
     }
   }
   ```

`BROWSER_URL` defaults to `http://127.0.0.1:9333`. Logs go to stderr.

## Layout

| File | What it does |
|---|---|
| `src/server.rs`, `src/server/devtools.rs` | MCP tool definitions (rmcp) |
| `src/browser.rs` | Pages, navigation, screenshots, evaluate |
| `src/browser/input.rs` | Snapshot, click, drag, keyboard, forms |
| `src/browser/devtools.rs` | Emulation, traces, heap snapshots, screencast |
| `src/collectors.rs` | Per-tab console and network buffers |
| `src/snapshot.rs` | Accessibility tree to text, stable uids |
| `src/mov.rs` | Minimal QuickTime MJPEG writer |
| `bench/bench.py` | Memory benchmark against the Node server |
