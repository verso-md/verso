"""Browser check of the Home view against a real daemon.

Not run in CI. Needs Python Playwright (`pip install playwright` and
`playwright install chromium`) and a build with the current SPA embedded:

    just build-all   # or: (cd ui && npm run build) && cargo build --bin verso
    python3 -I ui/e2e/home_live.py target/debug/verso [screenshot-dir]

Everything runs on free ports with a state directory of its own, against a
stand-in for the sync server, and only what it started is stopped. Exits
non-zero on the first failed check.
"""
import base64, hashlib, json, os, re, shutil, socket, struct, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from playwright.sync_api import expect, sync_playwright

BIN = os.path.abspath(sys.argv[1])
SHOTS = os.path.abspath(sys.argv[2]) if len(sys.argv) > 2 else None
REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
# In the home directory's place, so paths show as `~/...`.
HOME = os.path.realpath(tempfile.mkdtemp(prefix="verso-home-e2e-"))
DOCS = os.path.join(HOME, "notes")
REMOTES = os.path.join(HOME, "remotes")


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


PORT, SERVE_PORT, VITE_PORT = free_port(), free_port(), free_port()
ENV = {**os.environ, "HOME": HOME, "VERSO_HOME": os.path.join(HOME, ".verso"), "VERSO_DAEMON_PORT": str(PORT),
       "VERSO_AUTHOR_NAME": "Ann", "VERSO_AUTHOR_EMAIL": "ann@example.com"}
ENV.pop("VERSO_AGENT", None)


def verso(*args, **env):
    out = subprocess.run([BIN, *args], cwd=HOME, env={**ENV, **env}, capture_output=True, text=True)
    if out.returncode:
        sys.exit(f"verso {args} failed: {out.stderr}")
    return out.stdout.strip()


def write(path, text):
    with open(path, "w") as f:
        f.write(text)


# -- The sync server's stand-in: one store per document ID, in REMOTES ------

class Remote(BaseHTTPRequestHandler):
    slow = threading.Event()
    sockets = []

    def log_message(self, *_):
        pass

    def store(self, doc_id):
        return os.path.join(REMOTES, doc_id, ".verso.doc")

    def pull(self, doc_id):
        store, objects = self.store(doc_id), []
        read = lambda name: open(os.path.join(store, name), "rb").read()
        head = read("HEAD").decode().strip()
        todo, seen = [head], set()
        while todo:
            rev = todo.pop()
            if rev in seen:
                continue
            seen.add(rev)
            data = read(f"objects/{rev}").decode()
            fields = [line.split(":", 1) for line in data.splitlines() if ":" in line]
            todo += [v for k, v in fields if k == "parent"]
            content = next(v for k, v in fields if k == "content-hash")
            objects.append({"revisionData": data, "contentBlob": base64.b64encode(read(f"objects/{content}")).decode()})
        people = [json.loads(line) for line in read("contributors.jsonl").splitlines() if line]
        return {"head": head, "objects": objects, "comments": [], "suggestions": [], "assetBlobs": [], "contributors": people}

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        q, v = req["query"], req["variables"]
        if "documentSyncStates" in q:
            # No remote has comments.
            data = {"documentSyncStates": [
                {"docId": i, "head": self.pull(i)["head"], "commentsDigest": hashlib.sha256().hexdigest()} for i in v["ids"]]}
        elif "pull(" in q:
            while Remote.slow.is_set():
                time.sleep(0.05)
            data = {"pull": self.pull(v["id"])}
        else:
            data = None
        body = json.dumps({"data": data} if data else {"errors": [{"message": "not supported"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        key = self.headers.get("Sec-WebSocket-Key", "") + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        self.send_response(101)
        self.send_header("Connection", "Upgrade")
        self.send_header("Upgrade", "websocket")
        self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(key.encode()).digest()).decode())
        self.end_headers()
        self.wfile.flush()
        Remote.sockets.append(self.connection)
        while self.connection.recv(1024):
            pass

    @classmethod
    def announce(cls):
        text = b'{"type":"doc"}'
        for s in cls.sockets:
            try:
                s.sendall(struct.pack("BB", 0x81, len(text)) + text)
            except OSError:
                pass


class Server(ThreadingHTTPServer):
    daemon_threads = True


# -- Documents --------------------------------------------------------------

def make_doc(name, text, remote_url=None, allow=True):
    file = os.path.join(DOCS, f"{name}.md")
    verso("new", file)
    write(file, text)
    verso("commit", file, "-m", "write")
    if remote_url:
        doc_id = (name + "0" * 12)[:12]
        copy = os.path.join(REMOTES, doc_id)
        os.makedirs(copy)
        shutil.copy(file, os.path.join(copy, "doc.md"))
        shutil.copytree(os.path.join(DOCS, f".verso.{name}"), os.path.join(copy, ".verso.doc"))
        verso("remote", file, "add", "origin", remote_url, "--doc-id", doc_id)
        if allow:
            verso("daemon", "allow", file)
    return file


def commit_on_remote(name, text):
    """As someone else, whose machine keeps its own index."""
    file = os.path.join(REMOTES, (name + "0" * 12)[:12], "doc.md")
    write(file, text)
    verso("commit", file, "-m", "more", VERSO_AUTHOR_NAME="Bob", VERSO_AUTHOR_EMAIL="bob@example.com",
          VERSO_HOME=os.path.join(HOME, "bob"))


def ok(what):
    print("ok   " + what, flush=True)


remote = Server(("127.0.0.1", 0), Remote)
threading.Thread(target=remote.serve_forever, daemon=True).start()
gone = f"http://127.0.0.1:{free_port()}"
url = f"http://127.0.0.1:{remote.server_port}"
os.makedirs(DOCS)
os.makedirs(REMOTES)
started = []
try:
    base = lambda title: f"# {title}\n\nOne.\n\nTwo.\n\nThree.\n"
    local = make_doc("local", base("Only here"))
    synced = make_doc("synced", base("In sync"), url)
    ahead = make_doc("ahead", base("Remote ahead"), url)
    clash = make_doc("clash", base("Clash"), url)
    offline = make_doc("offline", base("Unreachable"), gone)
    paused = make_doc("paused", base("Paused"), url)
    verso("daemon", "exclude", paused)

    # A row with everything on it: both counts, and the longest status.
    busy = make_doc("busy", base("Busy"), url)
    commit_on_remote("busy", base("Busy").replace("One", "1"))
    verso("comment", busy, "add", "--quote", "Two.", "Why?")
    verso("suggest", busy, "create", "--line", "7", "Three!")
    write(busy, base("Busy") + "\nUncommitted.\n")

    write(ahead, base("Remote ahead") + "\nUncommitted.\n")
    commit_on_remote("ahead", base("Remote ahead").replace("One", "1"))
    config = os.path.join(DOCS, ".verso.clash", "config.toml")
    text = open(config).read()
    assert "auto_resolve = true" in text, text
    write(config, text.replace("auto_resolve = true", "auto_resolve = false"))
    commit_on_remote("clash", base("Clash").replace("Two", "Theirs"))
    write(clash, base("Clash").replace("Two", "Ours"))
    verso("commit", clash, "-m", "ours")

    with sync_playwright() as pw:
        browser = pw.chromium.launch()
        page = browser.new_page(viewport={"width": 1000, "height": 700})
        loads = []
        page.on("load", lambda _: loads.append(page.url))
        page.goto(verso("open", "--no-open", DOCS))
        row = lambda title: page.locator(".doc-link").filter(has=page.get_by_text(title, exact=True))
        status = lambda title: row(title).locator(".sync")

        def shows(title, label, timeout=20_000):
            expect(status(title)).to_have_text(label, timeout=timeout)
            ok(f"{title!r} is {label!r}")

        shows("In sync", "synced")
        shows("Remote ahead", "remote updates waiting")
        shows("Clash", "conflict")
        shows("Unreachable", "offline")
        shows("Paused", "sync paused")
        expect(status("Only here")).to_have_count(0)
        expect(row("Only here").locator(".path")).to_have_text("~/notes/local.md")
        ok("a document without a remote has no status, and paths are compact")
        page.evaluate("window.notReloaded = true")

        def shot(name):
            if SHOTS:
                page.screenshot(path=os.path.join(SHOTS, f"{name}.png"))

        verso("comment", local, "add", "--quote", "One.", "Why?")
        expect(row("Only here")).to_contain_text("1 comment", timeout=20_000)
        ok("a comment made with the CLI is counted")
        expect(page.locator(".doc-link").first).to_contain_text("Only here")
        ok("the document used last is first")
        shot("statuses")

        Remote.slow.set()
        commit_on_remote("synced", base("In sync, from Bob"))
        Remote.announce()
        shows("In sync", "syncing")
        shot("syncing")
        Remote.slow.clear()
        shows("In sync, from Bob", "synced")
        ok("a remote change arrives")

        # Without the edits that were in the way.
        write(ahead, base("Remote ahead"))
        verso("daemon", "sync", ahead)
        shows("Remote ahead", "synced")

        # Kill the daemon: the page keeps its list, and catches up once back.
        info = json.load(open(os.path.join(ENV["VERSO_HOME"], "daemon.json")))
        os.kill(info["pid"], 9)
        expect(page.locator(".topbar")).to_contain_text("reconnecting", timeout=10_000)
        shot("reconnecting")
        write(local, base("Renamed meanwhile"))
        verso("commit", local, "-m", "rename")
        added = make_doc("added", base("Added meanwhile"))
        verso("daemon", "start")
        expect(row("Renamed meanwhile")).to_have_count(1, timeout=40_000)
        expect(row("Added meanwhile")).to_have_count(1)
        expect(page.locator(".topbar")).not_to_contain_text("reconnecting")
        ok("the list catches up after the connection was lost")
        verso("comment", added, "add", "--quote", "Two.", "And live again")
        expect(row("Added meanwhile")).to_contain_text("1 comment", timeout=20_000)
        ok("and is live again")
        os.remove(added)
        verso("daemon", "status")  # Looks at the files now, not at the next sweep.
        expect(row("Added meanwhile")).to_have_count(0, timeout=10_000)
        shutil.rmtree(os.path.join(DOCS, ".verso.added"))
        ok("a deleted document leaves the list")
        assert page.evaluate("window.notReloaded"), "the page was reloaded"
        ok("all without a reload")

        page.set_viewport_size({"width": 360, "height": 700})
        for text in ("1 comment", "1 suggestion", "remote updates waiting"):
            expect(row("Busy")).to_contain_text(text)
        # The list scrolls in an element of its own.
        assert page.evaluate("(e => e.scrollWidth <= e.clientWidth)(document.querySelector('.home-view'))"), "scrolls sideways"
        row("Busy").scroll_into_view_if_needed()
        shot("narrow")
        ok("everything fits a narrow screen")
        page.set_viewport_size({"width": 1000, "height": 700})

        # `verso serve`, with no daemon API.
        started.append(subprocess.Popen([BIN, "serve", DOCS, "--no-open", "--port", str(SERVE_PORT), "--strict-port"],
                                        env=ENV, cwd=HOME, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        vite = os.path.join(REPO, "ui", "node_modules", ".bin", "vite")

        def start_vite(api_port, port):
            started.append(subprocess.Popen([vite, "--port", str(port), "--strict-port", "--host", "127.0.0.1"],
                                            cwd=os.path.join(REPO, "ui"), env={**os.environ, "VERSO_API_PORT": str(api_port)},
                                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))

        def wait_port(port):
            for _ in range(200):
                with socket.socket() as s:
                    if s.connect_ex(("127.0.0.1", port)) == 0:
                        return
                time.sleep(0.1)
            sys.exit(f"nothing on port {port}")

        dev_daemon = free_port()
        start_vite(SERVE_PORT, VITE_PORT)
        start_vite(PORT, dev_daemon)
        for port in (SERVE_PORT, VITE_PORT, dev_daemon):
            wait_port(port)
        for port, name in ((SERVE_PORT, "verso serve"), (VITE_PORT, "the dev server, with verso serve")):
            page.goto(f"http://127.0.0.1:{port}/home")
            expect(page.locator(".doc-link").filter(has_text="Clash")).to_contain_text("clash.md", timeout=20_000)
            expect(page.locator(".sync")).to_have_count(0)
            ok(f"Home works on {name}")
        shot("serve")
        # The browser's session cookie is for every port of the host.
        page.goto(f"http://127.0.0.1:{dev_daemon}/home")
        shows("Clash", "conflict")
        write(local, base("Seen through the proxy"))
        verso("commit", local, "-m", "rename")
        expect(row("Seen through the proxy")).to_have_count(1, timeout=20_000)
        ok("Home is live on the dev server, with a daemon")

        # The command on the page is one that runs, from the document's directory.
        detail = row("Clash").locator(".detail").inner_text()
        command = re.search(r"`verso (merge [^`]+)`", detail)[1].split()
        merge = subprocess.run([BIN, *command], cwd=DOCS, env=ENV, capture_output=True, text=True)
        assert merge.returncode == 0 and "Merged" in merge.stdout, f"{command}: {merge.stdout}{merge.stderr}"
        ok(f"`verso {' '.join(command)}`, as shown on the page, merges")
        browser.close()
finally:
    for p in started:
        p.terminate()
        p.wait()
    subprocess.run([BIN, "daemon", "stop"], env=ENV, cwd=HOME, capture_output=True)
    shutil.rmtree(HOME, ignore_errors=True)
print("all checks passed")
