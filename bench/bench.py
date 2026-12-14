#!/usr/bin/env python3
"""Memory benchmark: browser-mcp (Rust) vs chrome-devtools-mcp (Node).

Each server is started directly (no npx wrapper) so its own PID is measured.
Load per round, in one fresh tab served from a local HTTP server:
12k console.log lines + 1.2k fetch requests. Three rounds, then the tab is closed.
Memory = "Physical footprint" from macOS `vmmap --summary`.

Usage:
  python3 bench/bench.py --rust target/release/browser-mcp \
      --node ~/.npm/_npx/<hash>/node_modules/chrome-devtools-mcp/out/Default/gen/src/bin/chrome-devtools-mcp.js
"""
import argparse, json, os, re, subprocess, sys, tempfile, threading, time, urllib.request
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer

BROWSER = os.environ.get("BROWSER_URL", "http://127.0.0.1:9333")
PORT = 8765
ROUNDS = 3
LOAD = """async () => {
  for (let i = 0; i < 12000; i++) console.log('bench log line ' + i + ' ' + 'x'.repeat(40));
  await Promise.all(Array.from({length: 1200}, (_, i) => fetch('/missing?i=' + i).catch(() => 0)));
  return 'ok';
}"""


class Quiet(SimpleHTTPRequestHandler):
    def log_message(self, *a):
        pass


def footprint_mb(pid):
    out = subprocess.run(["vmmap", "--summary", str(pid)], capture_output=True, text=True).stdout
    m = re.search(r"Physical footprint:\s+([\d.]+)([KMG])", out)
    if not m:
        return float("nan")
    n, unit = float(m.group(1)), m.group(2)
    return n / 1024 if unit == "K" else n * 1024 if unit == "G" else n


class Client:
    def __init__(self, cmd, env=None):
        self.p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, text=True, env=env)
        self.n = 0
        self.send("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                 "clientInfo": {"name": "bench", "version": "0"}})
        self.send("notifications/initialized", notify=True)
        self.tools = {t["name"]: t for t in self.send("tools/list")["result"]["tools"]}
        self.page_id = None  # Node 1.16 wants pageId on page tools

    def args_for(self, name, args):
        req = self.tools[name]["inputSchema"].get("required", [])
        if "pageId" in req and self.page_id is not None:
            args = dict(args, pageId=self.page_id)
        return args

    def send(self, method, params=None, notify=False):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        if not notify:
            self.n += 1
            msg["id"] = self.n
        self.p.stdin.write(json.dumps(msg) + "\n")
        self.p.stdin.flush()
        if notify:
            return None
        while True:
            line = self.p.stdout.readline()
            if not line:
                raise RuntimeError("server exited")
            r = json.loads(line)
            if r.get("id") == self.n:
                return r

    def call(self, name, **args):
        r = self.send("tools/call", {"name": name, "arguments": self.args_for(name, args)})
        if "error" in r:
            raise RuntimeError(f"{name}: {r['error']}")
        text = "\n".join(c.get("text", "") for c in r["result"]["content"])
        if r["result"].get("isError"):
            raise RuntimeError(f"{name}: {text[:300]}")
        return text

    def evaluate(self, fn_src):
        props = self.tools["evaluate_script"]["inputSchema"].get("properties", {})
        if "function" in props:  # Node takes a function declaration
            return self.call("evaluate_script", function=fn_src)
        return self.call("evaluate_script", expression=f"({fn_src})()")

    def stop(self):
        self.p.stdin.close()
        try:
            self.p.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.p.kill()  # only the PID this script started


def close_tab(marker):
    with urllib.request.urlopen(f"{BROWSER}/json/list") as r:
        for t in json.load(r):
            if marker in t.get("url", ""):
                urllib.request.urlopen(urllib.request.Request(f"{BROWSER}/json/close/{t['id']}", method="PUT")).read()


def limit(c, tool):
    props = c.tools[tool]["inputSchema"].get("properties", {})
    return {"limit": 100000} if "limit" in props else {}


def count_entries(text):
    # Rust: one entry per line. Node: entry lines start with "msgid=" or "reqid=".
    lines = [l for l in text.splitlines() if l.strip()]
    tagged = [l for l in lines if re.match(r"\s*(msgid|reqid)=", l)]
    return len(tagged) if tagged else len(lines)


def run(label, cmd, env=None):
    c = Client(cmd, env)
    pid = c.p.pid
    time.sleep(3)
    rows = [("fresh", footprint_mb(pid), "", "")]
    marker = f"bench={label}-{int(time.time())}"
    out = c.call("new_page", url=f"http://127.0.0.1:{PORT}/?{marker}")
    for line in out.splitlines():  # Node lists pages as "N: title (url)"
        m = re.match(r"\s*(\d+):.*" + re.escape(marker), line)
        if m:
            c.page_id = int(m.group(1))
    time.sleep(1)
    for i in range(1, ROUNDS + 1):
        c.evaluate(LOAD)
        time.sleep(2)
        con = count_entries(c.call("list_console_messages", **limit(c, "list_console_messages")))
        net = count_entries(c.call("list_network_requests", **limit(c, "list_network_requests")))
        rows.append((f"round {i}", footprint_mb(pid), con, net))
    close_tab(marker)
    time.sleep(3)
    rows.append(("tab closed", footprint_mb(pid), "", ""))
    c.stop()
    return rows


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rust", required=True)
    ap.add_argument("--node")
    a = ap.parse_args()

    root = tempfile.mkdtemp()
    open(os.path.join(root, "index.html"), "w").write("<title>bench</title><p>bench</p>")
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), lambda *x: Quiet(*x, directory=root))
    threading.Thread(target=srv.serve_forever, daemon=True).start()

    results = {"rust": run("rust", [a.rust], dict(os.environ, BROWSER_URL=BROWSER))}
    if a.node:
        results["node"] = run("node", ["node", a.node, "--browserUrl", BROWSER])
    srv.shutdown()

    for name, rows in results.items():
        print(f"\n{name}")
        print(f"  {'stage':<11} {'MB':>8} {'console lines':>14} {'network lines':>14}")
        for stage, mb, con, net in rows:
            print(f"  {stage:<11} {mb:>8.1f} {con!s:>14} {net!s:>14}")
    json.dump(results, open(os.path.join(os.path.dirname(__file__), "last_run.json"), "w"), indent=1)


if __name__ == "__main__":
    main()
