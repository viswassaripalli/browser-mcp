// Milestone 7: accessibility snapshot and input (mouse, keyboard, forms).
use std::time::Duration;

use chromiumoxide::cdp::browser_protocol::accessibility::{AxNode, GetFullAxTreeParams};
use chromiumoxide::cdp::browser_protocol::dom::{
    BackendNodeId, DescribeNodeParams, ResolveNodeParams, SetFileInputFilesParams,
};
use chromiumoxide::cdp::browser_protocol::input::{
    DispatchDragEventParams, DispatchDragEventType, DispatchKeyEventParams, DispatchKeyEventType,
    DispatchMouseEventParams, DragDataItem, EventDragIntercepted, SetInterceptDragsParams,
    DispatchMouseEventType, InsertTextParams, MouseButton,
};
use chromiumoxide::cdp::js_protocol::runtime::{
    CallArgument, CallFunctionOnParams, EvaluateParams, RemoteObjectId,
};
use chromiumoxide::keys::USKEYBOARD_LAYOUT;
use chromiumoxide::layout::Point;
use chromiumoxide::Page;
use futures::StreamExt;

use super::{BrowserState, check_exception};
use crate::snapshot;

impl BrowserState {
    pub async fn snapshot(&self, selector: Option<&str>, verbose: bool) -> anyhow::Result<String> {
        let page = self.current().await?;
        let root = match selector {
            Some(sel) => Some(backend_for_selector(&page, sel).await?),
            None => None,
        };
        let resp = page.execute(GetFullAxTreeParams::default()).await?;
        let frames = iframe_trees(&page, &resp.result.nodes).await;
        let tab = self.target().await?;
        let mut all = self.uids.lock().unwrap();
        let uids = all.entry(tab).or_default();
        uids.trim();
        snapshot::render(&resp.result.nodes, root, verbose, uids, &frames)
    }

    // DOM node behind a uid, in the tab this call acts on.
    pub(super) async fn backend(&self, uid: u32) -> anyhow::Result<BackendNodeId> {
        let tab = self.target().await?;
        self.uids
            .lock()
            .unwrap()
            .get(&tab)
            .and_then(|u| u.get(uid))
            .ok_or_else(|| anyhow::anyhow!("unknown uid {uid}; call take_snapshot"))
    }

    // Run `js` on the uid's node; it returns a (related) element, e.g. the
    // parent of a text node. Gives that element's DOM node.
    pub(super) async fn element_backend(&self, uid: u32, js: &str) -> anyhow::Result<BackendNodeId> {
        let object_id = self.object_for(uid).await?;
        let page = self.current().await?;
        let call = CallFunctionOnParams::builder()
            .function_declaration(js)
            .object_id(object_id)
            .build()
            .map_err(anyhow::Error::msg)?;
        let r = page.execute(call).await?;
        check_exception(&r.result.exception_details)?;
        let obj = r.result.result.object_id.clone().ok_or_else(|| anyhow::anyhow!("uid {uid}: no element"))?;
        let node = page.execute(DescribeNodeParams::builder().object_id(obj).build()).await?;
        Ok(node.result.node.backend_node_id)
    }

    // The JS object for the element behind `uid`.
    pub(super) async fn object_for(&self, uid: u32) -> anyhow::Result<RemoteObjectId> {
        let backend = self.backend(uid).await?;
        let page = self.current().await?;
        let node = page
            .execute(ResolveNodeParams::builder().backend_node_id(backend).build())
            .await
            .map_err(|_| anyhow::anyhow!("uid {uid} is gone from the page; call take_snapshot"))?;
        node.result
            .object
            .object_id
            .clone()
            .ok_or_else(|| anyhow::anyhow!("uid {uid} has no JS object"))
    }

    // Run `js` as a method of the element behind `uid` (`this` = the element).
    pub(super) async fn call_on(&self, uid: u32, js: &str, arg: serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let object_id = self.object_for(uid).await?;
        let page = self.current().await?;
        let call = CallFunctionOnParams::builder()
            .function_declaration(js)
            .object_id(object_id)
            .argument(CallArgument::builder().value(arg).build())
            .return_by_value(true)
            .await_promise(true)
            .build()
            .map_err(anyhow::Error::msg)?;
        let resp = page.execute(call).await?;
        check_exception(&resp.result.exception_details)?;
        Ok(resp.result.result.value.clone().unwrap_or(serde_json::Value::Null))
    }

    // Scroll the element into view, return the centre of its box.
    async fn center(&self, uid: u32) -> anyhow::Result<Point> {
        // Inside an iframe, add each frame's offset to get page coordinates.
        const JS: &str = "function() {
            const el = this.nodeType === 1 ? this : this.parentElement;
            el.scrollIntoView({block: 'center', inline: 'center'});
            const r = el.getBoundingClientRect();
            let x = r.x + r.width / 2, y = r.y + r.height / 2;
            for (let w = el.ownerDocument.defaultView; w && w.frameElement; w = w.parent) {
                const f = w.frameElement, fr = f.getBoundingClientRect();
                x += fr.x + f.clientLeft; y += fr.y + f.clientTop;
            }
            return [x, y];
        }";
        let v = self.call_on(uid, JS, serde_json::Value::Null).await?;
        let [x, y]: [f64; 2] = serde_json::from_value(v)?;
        Ok(Point { x, y })
    }

    // Real mouse events at the element's centre, like a user's click.
    pub async fn click(&self, uid: u32, double: bool) -> anyhow::Result<&'static str> {
        const DISABLED: &str = "function() {
            const el = this.nodeType === 1 ? this : this.parentElement;
            return el.matches(':disabled') || !!el.closest('[aria-disabled=true]');
        }";
        if self.call_on(uid, DISABLED, serde_json::Value::Null).await? == serde_json::Value::Bool(true) {
            anyhow::bail!("uid {uid} is disabled; nothing was clicked");
        }
        let point = self.center(uid).await?;
        let page = self.current().await?;
        // A hidden (background) tab draws no frames, and mouse moves wait for
        // a frame (~5s each). Press and release don't, and carry the position.
        let hidden = is_hidden(&page).await;
        let clicks = async {
            if !hidden {
                mouse(&page, DispatchMouseEventType::MouseMoved, point, 0).await?;
            }
            for count in 1..=if double { 2 } else { 1 } {
                mouse(&page, DispatchMouseEventType::MousePressed, point, count).await?;
                mouse(&page, DispatchMouseEventType::MouseReleased, point, count).await?;
            }
            anyhow::Ok(())
        };
        // A click that opens alert/confirm doesn't finish until the dialog
        // is handled, so don't wait the full request timeout for it.
        match tokio::time::timeout(Duration::from_secs(3), clicks).await {
            Ok(r) => {
                r?;
                Ok("clicked")
            }
            Err(_) => {
                // A hidden tab draws no frames, so its input waits ~5s per event.
                Ok(if hidden {
                    "click sent, but the background tab did not confirm it; check the page"
                } else {
                    "clicked; the page is now blocked, probably by a dialog: call handle_dialog"
                })
            }
        }
    }

    pub async fn hover(&self, uid: u32) -> anyhow::Result<&'static str> {
        let point = self.center(uid).await?;
        let page = self.current().await?;
        if is_hidden(&page).await {
            // Real moves would stall on a background tab: fire the events from JS.
            const JS: &str = "function() {
                const el = this.nodeType === 1 ? this : this.parentElement;
                const r = el.getBoundingClientRect();
                const o = {bubbles: true, composed: true, clientX: r.x + r.width / 2, clientY: r.y + r.height / 2};
                for (const t of ['pointerover', 'pointerenter', 'mouseover', 'mouseenter', 'pointermove', 'mousemove'])
                    el.dispatchEvent(t.startsWith('pointer') ? new PointerEvent(t, o) : new MouseEvent(t, o));
            }";
            self.call_on(uid, JS, serde_json::Value::Null).await?;
            return Ok("hover events sent from JavaScript (tab is in the background; CSS :hover does not apply)");
        }
        mouse(&page, DispatchMouseEventType::MouseMoved, point, 0).await?;
        Ok("hovering")
    }

    // Press on one element, move in steps, release on the other.
    // HTML5 drag-and-drop (draggable=true) needs Chrome's drag interception:
    // Chrome hands us the drag data, and we drop it on the target ourselves.
    pub async fn drag(&self, from: u32, to: u32) -> anyhow::Result<&'static str> {
        let a = self.center(from).await?;
        let page = self.current().await?;
        if is_hidden(&page).await {
            self.drag_js(from, to).await?;
            return Ok("dragged with JavaScript events (tab is in the background)");
        }
        let mut intercepted = page.event_listener::<EventDragIntercepted>().await?;
        page.execute(SetInterceptDragsParams::new(true)).await?;
        let result = async {
            mouse(&page, DispatchMouseEventType::MouseMoved, a, 0).await?;
            mouse(&page, DispatchMouseEventType::MousePressed, a, 1).await?;
            let b = self.center(to).await?;
            for i in 1..=10 {
                let t = f64::from(i) / 10.0;
                let p = Point { x: a.x + (b.x - a.x) * t, y: a.y + (b.y - a.y) * t };
                mouse(&page, DispatchMouseEventType::MouseMoved, p, -1).await?;
            }
            // An HTML5 drag started: deliver it to the target.
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(300), intercepted.next()).await {
                let mut data = ev.data.clone();
                // chromiumoxide drops an empty `items` list, but Chrome requires it.
                if data.items.is_empty() {
                    data.items.push(DragDataItem::new("text/plain", ""));
                }
                for kind in [DispatchDragEventType::DragEnter, DispatchDragEventType::DragOver, DispatchDragEventType::Drop] {
                    page.execute(DispatchDragEventParams::new(kind, b.x, b.y, data.clone())).await?;
                }
            }
            mouse(&page, DispatchMouseEventType::MouseReleased, b, 1).await
        }
        .await;
        let _ = page.execute(SetInterceptDragsParams::new(false)).await;
        result.map(|_| "dragged")
    }

    // Background-tab drag: pointer/mouse events for drag libraries, then the
    // HTML5 drag sequence with one shared DataTransfer.
    async fn drag_js(&self, from: u32, to: u32) -> anyhow::Result<()> {
        let target = self.object_for(to).await?;
        let source = self.object_for(from).await?;
        let page = self.current().await?;
        const JS: &str = "function(dst) {
            const el = n => n.nodeType === 1 ? n : n.parentElement;
            const src = el(this); dst = el(dst);
            const at = (e) => { const r = e.getBoundingClientRect(); return {clientX: r.x + r.width / 2, clientY: r.y + r.height / 2}; };
            const fire = (e, type, extra) => e.dispatchEvent(
                type.startsWith('pointer') ? new PointerEvent(type, {bubbles: true, cancelable: true, composed: true, pointerId: 1, isPrimary: true, ...extra})
                : type.startsWith('drag') || type === 'drop' ? new DragEvent(type, {bubbles: true, cancelable: true, composed: true, ...extra})
                : new MouseEvent(type, {bubbles: true, cancelable: true, composed: true, ...extra}));
            const a = at(src), b = at(dst);
            fire(src, 'pointerdown', {...a, buttons: 1}); fire(src, 'mousedown', {...a, buttons: 1});
            fire(dst, 'pointermove', {...b, buttons: 1}); fire(dst, 'mousemove', {...b, buttons: 1});
            if (src.draggable) {
                const dataTransfer = new DataTransfer();
                fire(src, 'dragstart', {...a, dataTransfer});
                fire(dst, 'dragenter', {...b, dataTransfer});
                fire(dst, 'dragover', {...b, dataTransfer});
                fire(dst, 'drop', {...b, dataTransfer});
                fire(src, 'dragend', {...b, dataTransfer});
            }
            fire(dst, 'pointerup', b); fire(dst, 'mouseup', b);
        }";
        let call = CallFunctionOnParams::builder()
            .function_declaration(JS)
            .object_id(source)
            .argument(CallArgument::builder().object_id(target).build())
            .build()
            .map_err(anyhow::Error::msg)?;
        let r = page.execute(call).await?;
        check_exception(&r.result.exception_details)
    }

    // Replace the field's content. <select>: pick by option value or label.
    // Checkbox/radio/switch: "true" or "false".
    pub async fn fill(&self, uid: u32, value: &str) -> anyhow::Result<()> {
        // Returns true when it handled the element itself, false to type the text.
        const JS: &str = "function(v) {
            this.focus();
            if (this.tagName === 'SELECT') {
                const o = [...this.options].find(o => o.value === v || o.label === v || o.text === v);
                if (!o) throw new Error('no option ' + JSON.stringify(v));
                this.value = o.value;
                this.dispatchEvent(new Event('input', {bubbles: true}));
                this.dispatchEvent(new Event('change', {bubbles: true}));
                return true;
            }
            const role = this.getAttribute('role');
            if (this.type === 'checkbox' || this.type === 'radio' || role === 'checkbox' || role === 'switch' || role === 'radio') {
                const want = v === 'true';
                const now = this.checked ?? this.getAttribute('aria-checked') === 'true';
                if (now !== want) this.click();
                return true;
            }
            if (typeof this.select === 'function') this.select();
            else {
                const r = document.createRange();
                r.selectNodeContents(this);
                getSelection().removeAllRanges();
                getSelection().addRange(r);
            }
            return false;
        }";
        let done = self.call_on(uid, JS, value.into()).await?;
        if done == serde_json::Value::Bool(true) {
            return Ok(());
        }
        if value.is_empty() {
            self.press_key("Backspace").await // deletes the selection
        } else {
            self.type_text(value, None).await
        }
    }

    pub async fn fill_form(&self, elements: &[(u32, String)]) -> anyhow::Result<()> {
        for (uid, value) in elements {
            self.fill(*uid, value)
                .await
                .map_err(|e| anyhow::anyhow!("uid {uid}: {e:#}"))?;
        }
        Ok(())
    }

    // Like typing or pasting into the focused element: fires the input
    // events that frameworks listen to. Then optionally press a key.
    pub async fn type_text(&self, text: &str, submit_key: Option<&str>) -> anyhow::Result<()> {
        let page = self.current().await?;
        page.execute(InsertTextParams::new(text)).await?;
        if let Some(key) = submit_key {
            self.press_key(key).await?;
        }
        Ok(())
    }

    // A key or combination on the focused element: "Enter", "a", "Control+A",
    // "Control+Shift+R", "Control++". Modifiers: Control, Shift, Alt, Meta.
    pub async fn press_key(&self, combo: &str) -> anyhow::Result<()> {
        let (mods, key) = split_combo(combo);
        let mut bits = 0;
        for m in &mods {
            bits |= match *m {
                "Alt" => 1,
                "Control" => 2,
                "Meta" => 4,
                "Shift" => 8,
                other => anyhow::bail!("unknown modifier {other:?}: use Control, Shift, Alt or Meta"),
            };
        }
        let page = self.current().await?;
        let mut held = 0;
        for m in &mods {
            held |= match *m { "Alt" => 1, "Control" => 2, "Meta" => 4, _ => 8 };
            key_event(&page, m, DispatchKeyEventType::RawKeyDown, held, false).await?;
        }
        // Shortcuts (Control/Alt/Meta held) must not type their letter.
        let types = bits & 0b0111 == 0;
        let down = key_event(&page, key, DispatchKeyEventType::KeyDown, bits, types).await;
        let up = key_event(&page, key, DispatchKeyEventType::KeyUp, bits, false).await;
        for m in mods.iter().rev() {
            held &= !match *m { "Alt" => 1, "Control" => 2, "Meta" => 4, _ => 8 };
            key_event(&page, m, DispatchKeyEventType::KeyUp, held, false).await?;
        }
        down.and(up)
    }

    pub async fn upload_file(&self, uid: u32, paths: Vec<String>) -> anyhow::Result<()> {
        // The snapshot may show the input's inner "Choose file" button.
        const JS: &str = "function() {
            if (this.type === 'file') return this;
            const host = this.getRootNode().host;
            if (host && host.type === 'file') return host;
            return (this.querySelector && this.querySelector('input[type=file]')) || this;
        }";
        let backend = self.element_backend(uid, JS).await?;
        let page = self.current().await?;
        let mut p = SetFileInputFilesParams::new(paths);
        p.backend_node_id = Some(backend);
        page.execute(p)
            .await
            .map_err(|e| anyhow::anyhow!("uid {uid} is not a file input ({e})"))?;
        Ok(())
    }

    // Poll until any of `texts` is in the page, or time runs out.
    // visible=false (default) also matches hidden text.
    pub async fn wait_for(&self, texts: &[String], visible: bool, timeout: Duration) -> anyhow::Result<String> {
        if texts.is_empty() {
            anyhow::bail!("give at least one text");
        }
        let page = self.current().await?;
        let prop = if visible { "innerText" } else { "textContent" };
        // to_string on JSON strings gives safely quoted JS string literals.
        let js = format!(
            "(() => {{ const t = document.body ? document.body.{prop} : ''; return {}.find(s => t.includes(s)) ?? null; }})()",
            serde_json::Value::from(texts.to_vec())
        );
        let poll = async {
            loop {
                let found = page
                    .evaluate(js.as_str())
                    .await
                    .ok()
                    .and_then(|r| r.into_value::<Option<String>>().ok())
                    .flatten();
                if let Some(t) = found {
                    return t;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        tokio::time::timeout(timeout, poll)
            .await
            .map_err(|_| anyhow::anyhow!("none of {texts:?} appeared within {}ms", timeout.as_millis()))
    }
}

// "Control+Shift+A" -> (["Control", "Shift"], "A"). "Control++" -> (["Control"], "+").
fn split_combo(combo: &str) -> (Vec<&str>, &str) {
    if combo.len() > 1 && combo.ends_with("++") {
        let mods = combo[..combo.len() - 2].split('+').filter(|s| !s.is_empty()).collect();
        return (mods, "+");
    }
    let mut parts: Vec<&str> = combo.split('+').collect();
    let key = parts.pop().unwrap_or_default();
    (parts, key)
}

async fn key_event(page: &Page, key: &str, kind: DispatchKeyEventType, modifiers: i64, types: bool) -> anyhow::Result<()> {
    let def = USKEYBOARD_LAYOUT
        .iter()
        .find(|k| k.key == key)
        .ok_or_else(|| anyhow::anyhow!("unknown key {key:?}; use names like Enter, Tab, ArrowDown, a"))?;
    let text = def.text.or((def.key.len() == 1).then_some(def.key));
    let mut cmd = DispatchKeyEventParams::builder();
    // On macOS, Chrome runs editing shortcuts only when the event names the
    // command; a bare Meta+A key event does nothing.
    if cfg!(target_os = "macos") && modifiers & 4 != 0 && kind != DispatchKeyEventType::KeyUp {
        let shift = modifiers & 8 != 0;
        let command = match key.to_ascii_lowercase().as_str() {
            "a" => Some("selectAll"),
            "c" => Some("copy"),
            "v" => Some("paste"),
            "x" => Some("cut"),
            "z" if shift => Some("redo"),
            "z" => Some("undo"),
            _ => None,
        };
        if let Some(c) = command {
            cmd = cmd.command(c);
        }
    }
    let mut cmd = cmd
        .key(def.key)
        .code(def.code)
        .windows_virtual_key_code(def.key_code)
        .native_virtual_key_code(def.key_code)
        .modifiers(modifiers);
    // Keys that type something send text with keyDown; others use rawKeyDown.
    let kind = match (kind, text) {
        (DispatchKeyEventType::KeyDown, Some(t)) if types => {
            cmd = cmd.text(t);
            DispatchKeyEventType::KeyDown
        }
        (DispatchKeyEventType::KeyDown, _) => DispatchKeyEventType::RawKeyDown,
        (k, _) => k,
    };
    page.execute(cmd.r#type(kind).build().map_err(anyhow::Error::msg)?).await?;
    Ok(())
}

async fn mouse(page: &Page, kind: DispatchMouseEventType, p: Point, clicks: i64) -> anyhow::Result<()> {
    let mut cmd = DispatchMouseEventParams::builder().r#type(kind.clone()).x(p.x).y(p.y);
    match kind {
        // clicks = -1: move with the left button held (a drag).
        DispatchMouseEventType::MouseMoved if clicks < 0 => cmd = cmd.button(MouseButton::Left).buttons(1),
        DispatchMouseEventType::MouseMoved => {}
        _ => cmd = cmd.button(MouseButton::Left).buttons(1).click_count(clicks),
    }
    page.execute(cmd.build().map_err(anyhow::Error::msg)?).await?;
    Ok(())
}

// First element matching a CSS selector, as a DOM node id the a11y tree knows.
async fn backend_for_selector(page: &Page, selector: &str) -> anyhow::Result<BackendNodeId> {
    let js = format!("document.querySelector({})", serde_json::Value::from(selector));
    let r = page
        .execute(EvaluateParams::builder().expression(js).build().map_err(anyhow::Error::msg)?)
        .await?;
    check_exception(&r.result.exception_details)?;
    let obj = r
        .result
        .result
        .object_id
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no element matches {selector:?}"))?;
    let node = page
        .execute(DescribeNodeParams::builder().object_id(obj).build())
        .await?;
    Ok(node.result.node.backend_node_id)
}

// Is the tab in the background? Short timeout: a page blocked by a dialog
// never answers, and is treated as visible.
async fn is_hidden(page: &Page) -> bool {
    let check = page.evaluate("document.visibilityState === 'hidden'");
    tokio::time::timeout(Duration::from_millis(500), check)
        .await
        .ok()
        .and_then(|r| r.ok())
        .and_then(|r| r.into_value::<bool>().ok())
        .unwrap_or(false)
}

// Accessibility trees of same-process iframes (nested too), keyed by the
// <iframe> element. Cross-origin frames live in other processes: empty list.
async fn iframe_trees(page: &Page, nodes: &[AxNode]) -> snapshot::Frames {
    let mut frames = snapshot::Frames::new();
    let iframes = |nodes: &[AxNode]| -> Vec<BackendNodeId> {
        nodes
            .iter()
            .filter(|n| n.role.as_ref().and_then(|r| r.value.as_ref()).and_then(|v| v.as_str()) == Some("Iframe"))
            .filter_map(|n| n.backend_dom_node_id)
            .collect()
    };
    let mut pending = iframes(nodes);
    while let Some(b) = pending.pop() {
        if frames.contains_key(&b) || frames.len() >= 20 {
            continue;
        }
        let frame_id = page
            .execute(DescribeNodeParams::builder().backend_node_id(b).build())
            .await
            .ok()
            .and_then(|d| d.result.node.frame_id.clone());
        let tree = match frame_id {
            Some(f) => page
                .execute(GetFullAxTreeParams::builder().frame_id(f).build())
                .await
                .map(|r| r.result.nodes.clone())
                .unwrap_or_default(),
            None => Vec::new(),
        };
        pending.extend(iframes(&tree));
        frames.insert(b, tree);
    }
    frames
}
