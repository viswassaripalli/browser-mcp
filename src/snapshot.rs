use std::collections::HashMap;

use chromiumoxide::cdp::browser_protocol::accessibility::{AxNode, AxValue};
use chromiumoxide::cdp::browser_protocol::dom::BackendNodeId;

/// uid <-> DOM node for one tab. Kept across snapshots, so an element keeps
/// its uid and uids from an older snapshot still work.
#[derive(Default)]
pub struct Uids {
    by_uid: HashMap<u32, BackendNodeId>,
    by_node: HashMap<BackendNodeId, u32>,
    next: u32,
}

impl Uids {
    pub fn get(&self, uid: u32) -> Option<BackendNodeId> {
        self.by_uid.get(&uid).copied()
    }

    // Start over when the map has grown large.
    pub fn trim(&mut self) {
        if self.by_uid.len() > 50_000 {
            *self = Uids::default();
        }
    }

    fn assign(&mut self, node: Option<BackendNodeId>) -> u32 {
        if let Some(uid) = node.and_then(|b| self.by_node.get(&b)) {
            return *uid;
        }
        self.next += 1;
        if let Some(b) = node {
            self.by_uid.insert(self.next, b);
            self.by_node.insert(b, self.next);
        }
        self.next
    }
}

// Accessibility tree -> indented text with a uid per shown node.
// `root`: start at the node for this DOM element instead of the page.
// `verbose`: show every node, including ignored ones and unnamed wrappers.
pub fn render(
    nodes: &[AxNode],
    root: Option<BackendNodeId>,
    verbose: bool,
    uids: &mut Uids,
    frames: &Frames,
) -> anyhow::Result<String> {
    // Flat list -> lookup by id, so child_ids can be followed.
    let by_id: HashMap<&str, &AxNode> = nodes
        .iter()
        .map(|n| (n.node_id.inner().as_str(), n))
        .collect();

    let mut out = String::new();
    let start = match root {
        Some(b) => nodes
            .iter()
            .find(|n| n.backend_dom_node_id == Some(b))
            .ok_or_else(|| anyhow::anyhow!("the element has no accessibility content"))?,
        None => nodes
            .first()
            .ok_or_else(|| anyhow::anyhow!("empty accessibility tree"))?,
    };
    let mut w = Walk {
        verbose,
        out: &mut out,
        uids,
        frames,
    };
    w.walk(start, &by_id, 0, "");
    Ok(out)
}

/// Accessibility trees of iframes, by the <iframe> element's DOM node.
/// An empty list: the frame's content could not be read (cross-origin).
pub type Frames = HashMap<BackendNodeId, Vec<AxNode>>;

// What stays the same through the whole walk.
struct Walk<'a> {
    verbose: bool,
    out: &'a mut String,
    uids: &'a mut Uids,
    frames: &'a Frames,
}

impl Walk<'_> {
    fn walk(
        &mut self,
        node: &AxNode,
        by_id: &HashMap<&str, &AxNode>,
        depth: usize,
        parent_name: &str,
    ) {
        let verbose = self.verbose;
        let role = ax_text(&node.role);
        let name = ax_text(&node.name);
        // Hide noise: ignored nodes, and unnamed wrappers (div soup).
        // Their children still show, one level up.
        let noise = matches!(
            role.as_str(),
            "generic" | "none" | "InlineTextBox" | "LineBreak" | ""
        );
        // Text that only repeats its parent's label adds nothing.
        let echo = role == "StaticText" && name == parent_name;
        let show = verbose || (!node.ignored && !(noise && name.is_empty()) && !echo);

        let child_depth = if show {
            let uid = self.uids.assign(node.backend_dom_node_id);
            let indent = "  ".repeat(depth);
            self.out.push_str(&format!("{indent}uid={uid} {role}"));
            if verbose && node.ignored {
                self.out.push_str(" (ignored)");
            }
            if !name.is_empty() {
                self.out.push_str(&format!(" {:?}", truncate(&name, 100)));
            }
            let value = ax_text(&node.value);
            if !value.is_empty() {
                self.out
                    .push_str(&format!(" value={:?}", truncate(&value, 100)));
            }
            self.out.push_str(&states(node));
            self.out.push('\n');
            depth + 1
        } else {
            depth
        };

        // StaticText repeats its parent's name; its children are InlineTextBoxes.
        if role == "StaticText" && !verbose {
            return;
        }
        for child_id in node.child_ids.iter().flatten() {
            if let Some(child) = by_id.get(child_id.inner().as_str()) {
                self.walk(child, by_id, child_depth, &name);
            }
        }
        // An iframe's own document comes from a separate tree.
        if let Some(sub) = node.backend_dom_node_id.and_then(|b| self.frames.get(&b)) {
            match sub.first() {
                Some(root) => {
                    let sub_ids: HashMap<&str, &AxNode> = sub
                        .iter()
                        .map(|n| (n.node_id.inner().as_str(), n))
                        .collect();
                    self.walk(root, &sub_ids, child_depth, &name);
                }
                None => {
                    let indent = "  ".repeat(child_depth);
                    self.out.push_str(&format!(
                        "{indent}(cross-origin iframe: content not available)\n"
                    ));
                }
            }
        }
    }
}

// AxValue.value is JSON, usually a string.
fn ax_text(v: &Option<AxValue>) -> String {
    match v.as_ref().and_then(|v| v.value.as_ref()) {
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        Some(serde_json::Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max).collect();
    t.push('…');
    t
}

// State flags agents need: " checked", " disabled", " expanded=false", ...
fn states(node: &AxNode) -> String {
    let mut out = String::new();
    for p in node.properties.iter().flatten() {
        let name = p.name.as_ref();
        let v = p.value.value.as_ref();
        match name {
            "checked" | "pressed" => match v.and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or(v.as_bool().map(|b| b.to_string()))
            }) {
                Some(s) if s == "true" => out.push_str(&format!(" {name}")),
                Some(s) if s == "mixed" => out.push_str(&format!(" {name}=mixed")),
                _ => {}
            },
            "disabled" | "focused" | "required" | "selected" | "readonly" | "modal" | "invalid" => {
                if v.and_then(|v| v.as_bool()).unwrap_or(false)
                    || v.and_then(|v| v.as_str()).is_some_and(|s| s != "false")
                {
                    out.push_str(&format!(" {name}"));
                }
            }
            "expanded" => {
                if let Some(b) = v.and_then(|v| v.as_bool()) {
                    out.push_str(&format!(" expanded={b}"));
                }
            }
            _ => {}
        }
    }
    out
}
