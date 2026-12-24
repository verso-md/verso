"""Browser check of links to one revision (`?rev=<id>`), against a real `verso serve`.

Not run in CI. Needs Python Playwright (`pip install playwright` and
`playwright install chromium`) and a build with the current SPA embedded:

    just build-all   # or: (cd ui && npm run build) && cargo build --bin verso
    python3 -I ui/e2e/revision_links.py target/debug/verso [screenshot-dir]

The local half drives `verso serve` on a free port. For the hosted half, Playwright
answers for `https://verso.test/d/<doc_id>`: the same SPA with `__VERSO_API__` set as a
hosted server sets it, committed text only, and full revision IDs only. Exits non-zero
on the first failed check.
"""
import json, os, re, shutil, socket, subprocess, sys, tempfile, time, urllib.request
from playwright.sync_api import expect, sync_playwright

BIN = os.path.abspath(sys.argv[1])
SHOTS = os.path.abspath(sys.argv[2]) if len(sys.argv) > 2 else None
HOME = os.path.realpath(tempfile.mkdtemp(prefix="verso-revlinks-e2e-"))
DOC = os.path.join(HOME, "plan.md")
HOSTED = "https://verso.test"
HOSTED_DOC = "/d/abcdefghijkl"
PIXEL = '<svg xmlns="http://www.w3.org/2000/svg" width="120" height="30"><rect width="120" height="30" fill="#8b6834"/></svg>'
ENV = {**os.environ, "HOME": HOME, "VERSO_HOME": os.path.join(HOME, ".verso"),
       "VERSO_AUTHOR_NAME": "Ann", "VERSO_AUTHOR_EMAIL": "ann@example.com"}
ENV.pop("VERSO_AGENT", None)

# Notes every text on the page that belongs to the latest document only, while the
# address names a revision: that must not happen, not even for one frame.
WATCH = """
  window.leaks = [];
  const look = () => {
    const main = document.querySelector('.content-area')?.textContent ?? '';
    if (/[?&]rev=/.test(location.search) && /LATEST|UNCOMMITTED/.test(main)) window.leaks.push(location.href);
  };
  new MutationObserver(look).observe(document, { subtree: true, childList: true, characterData: true });
"""


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def verso(*args):
    out = subprocess.run([BIN, *args], cwd=HOME, env=ENV, capture_output=True, text=True)
    if out.returncode:
        sys.exit(f"verso {args} failed: {out.stderr}")
    return out.stdout.strip()


def write(text):
    with open(DOC, "w") as f:
        f.write(text)


def body(marker):
    filler = "".join(f"Paragraph {i}.\n\n" for i in range(40))
    return f"# Plan\n\n{marker} text.\n\n- [ ] Call the printer\n\n![chart](assets/chart.svg)\n\n{filler}## Details\n\nThe {marker} details.\n"


def ok(what):
    print("ok   " + what, flush=True)


PORT = free_port()
LOCAL = f"http://127.0.0.1:{PORT}"


def api(path):
    with urllib.request.urlopen(f"{LOCAL}/api/{path}") as r:
        return json.load(r)


serve = None
try:
    verso("new", DOC)
    os.makedirs(os.path.join(HOME, "assets"), exist_ok=True)
    with open(os.path.join(HOME, "assets", "chart.svg"), "w") as f:
        f.write(PIXEL)
    write(body("FIRST"))
    verso("commit", DOC, "-m", "first draft")
    write(body("REVIEWED"))
    verso("commit", DOC, "-m", "for review")
    serve = subprocess.Popen([BIN, "serve", DOC, "--no-open", "--port", str(PORT), "--strict-port"], env=ENV,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(100):
        try:
            api("doc")
            break
        except OSError:
            time.sleep(0.1)
    revs = {r["message"]: r["rev_id"] for r in api("revisions")}
    FIRST, HEAD = revs["first draft"], revs["for review"]

    with sync_playwright() as pw:
        browser = pw.chromium.launch()
        context = browser.new_context(viewport={"width": 1000, "height": 700})
        context.add_init_script(WATCH)
        context.add_init_script("navigator.clipboard.writeText = async t => { window.copied = t; };")
        page = context.new_page()
        page.set_default_timeout(10_000)
        expect.set_options(timeout=10_000)
        strip, prose = page.locator(".revision-strip"), page.locator("article.prose")
        error = page.locator(".error-state")
        back = page.get_by_role("button", name="Back to latest")

        def shot(name):
            if SHOTS:
                os.makedirs(SHOTS, exist_ok=True)
                page.screenshot(path=os.path.join(SHOTS, f"{name}.png"))

        def no_leaks():
            assert page.evaluate("window.leaks") == [], page.evaluate("window.leaks")

        def shows(marker, message):
            expect(prose).to_contain_text(f"{marker} text.")
            expect(strip).to_contain_text(message)
            no_leaks()

        def address(url):
            expect(page).to_have_url(url)

        # ---- Local ----
        page.goto(f"{LOCAL}/?rev={HEAD}")
        shows("REVIEWED", "This is the latest revision.")
        expect(strip).not_to_contain_text("Images")
        shot("local-head")
        write(body("UNCOMMITTED"))
        expect(strip).to_contain_text("uncommitted changes")
        shows("REVIEWED", "uncommitted changes")
        shot("local-uncommitted")
        page.reload()
        shows("REVIEWED", "uncommitted changes")
        ok("a link to HEAD shows it as committed, and says when there is uncommitted text")

        back.click()
        expect(prose).to_contain_text("UNCOMMITTED text.")
        address(f"{LOCAL}/")
        expect(strip).to_have_count(0)
        page.go_back()
        shows("REVIEWED", "uncommitted changes")
        address(f"{LOCAL}/?rev={HEAD}")
        page.go_forward()
        expect(prose).to_contain_text("UNCOMMITTED text.")
        address(f"{LOCAL}/")
        page.go_back()
        shows("REVIEWED", "uncommitted changes")
        ok("Back to latest, Back and Forward agree with the address")

        write(body("LATEST"))
        verso("commit", DOC, "-m", "after review")
        expect(strip).to_contain_text("There is a newer revision.")
        shows("REVIEWED", "There is a newer revision.")
        expect(strip).not_to_contain_text("Images")
        shot("local-newer")
        ok("a commit doesn't replace the revision on screen, and is announced")

        # Asks the server nothing again, and stays where it is.
        page.get_by_role("button", name=re.compile("^outline", re.I)).first.click()
        page.locator(".outline-pane").get_by_role("button", name="Details").click()
        address(f"{LOCAL}/?rev={HEAD}#details")
        page.evaluate("location.hash = '#plan'")
        expect(page.locator("#plan")).to_be_in_viewport()
        page.evaluate("location.hash = '#details'")
        expect(page.locator("#details")).to_be_in_viewport()
        shows("REVIEWED", "There is a newer revision.")
        page.goto("about:blank")
        page.goto(f"{LOCAL}/?rev={FIRST[:8]}#details")
        shows("FIRST", "There is a newer revision.")
        expect(page.locator("#details")).to_be_in_viewport()
        page.goto("about:blank")
        page.goto(f"{LOCAL}/?rev={FIRST[:8]}#anchor=FIRST%20details")
        shows("FIRST", "There is a newer revision.")
        expect(page.get_by_text("The FIRST details.")).to_be_in_viewport()
        ok("a prefix of 8 characters, heading links and #anchor= work on the named revision")

        page.locator(".topbar").get_by_role("button", name=re.compile("histor", re.I)).click()
        # Nobody else can open a local page's address.
        expect(page.get_by_role("button", name="Copy link to this revision")).to_have_count(0)
        page.locator(".revision-item").filter(has_text="for review").click()
        expect(prose).to_contain_text("REVIEWED text.")
        assert "rev=" not in page.url, page.url
        page.go_back()
        shows("FIRST", "There is a newer revision.")
        ok("picking a revision in the sidebar takes rev out of the address")

        for query, says in [("rev=ffffffff", "no such revision"), ("rev=abc", "valid revision"), ("rev=", "valid revision"),
                            (f"rev={HEAD.upper()}", "valid revision"), (f"rev={HEAD}&rev={FIRST}", "more than one revision")]:
            page.goto(f"{LOCAL}/?{query}")
            expect(error).to_contain_text(says)
            expect(prose).to_have_count(0)
            no_leaks()
        page.goto(f"{LOCAL}/?rev=ffffffff")
        expect(error).to_contain_text("no such revision")
        shot("local-unknown")
        page.get_by_role("button", name="Open the latest revision").click()
        expect(prose).to_contain_text("LATEST text.")
        address(f"{LOCAL}/")
        page.go_back()
        expect(error).to_contain_text("no such revision")
        expect(prose).to_have_count(0)
        no_leaks()
        # Back before the latest has loaded: the address names the bad revision again.
        page.goto("about:blank")
        page.goto(f"{LOCAL}/?rev=ffffffff")
        expect(error).to_contain_text("no such revision")
        slow = lambda route: (page.wait_for_timeout(400), route.continue_())
        page.route("**/api/comments", slow)
        page.get_by_role("button", name="Open the latest revision").click()
        page.evaluate("history.back()")
        page.wait_for_timeout(1500)
        expect(error).to_contain_text("no such revision")
        no_leaks()
        page.unroute("**/api/comments", slow)
        # Back from a second link that fails, to one that was on screen.
        page.goto("about:blank")
        page.goto(f"{LOCAL}/?rev={FIRST}")
        shows("FIRST", "There is a newer revision.")
        page.evaluate("history.pushState(null, '', '?rev=ffffffff'); dispatchEvent(new PopStateEvent('popstate'))")
        expect(error).to_contain_text("no such revision")
        # The outline is open since above, and mustn't keep the last view's headings.
        expect(page.locator(".outline-pane")).to_be_visible()
        expect(page.locator(".outline-pane")).not_to_contain_text("Details")
        page.go_back()
        shows("FIRST", "There is a newer revision.")
        expect(page.locator(".outline-pane")).to_contain_text("Details")
        # The document loads, but the request for the revision is cut off.
        cut = lambda route: route.abort()
        page.route("**/api/revisions/*", cut)
        page.reload()
        expect(error).to_contain_text("The connection was lost.")
        expect(page.get_by_role("button", name="Open the latest revision")).to_be_visible()
        page.unroute("**/api/revisions/*", cut)
        page.get_by_role("button", name="Retry").click()
        shows("FIRST", "There is a newer revision.")
        ok("a revision that isn't there gives an error, which offers the latest")

        verso("comment", DOC, "add", "Is this right?", "--quote", "LATEST details")
        comment = api("comments")[0]["id"]
        page.goto(f"{LOCAL}/?rev={FIRST}#comment={comment}")
        expect(page.locator(".popover")).to_contain_text("Is this right?")
        expect(prose).to_contain_text("LATEST text.")
        address(f"{LOCAL}/#comment={comment}")
        page.goto("about:blank")
        page.goto(f"{LOCAL}/?rev={FIRST}")
        shows("FIRST", "Go back to latest for comments")
        page.evaluate(f"location.hash = '#comment={comment}'")
        expect(page.locator(".popover")).to_contain_text("Is this right?")
        address(f"{LOCAL}/#comment={comment}")
        ok("a link to a comment opens the latest revision")

        # A tick that isn't saved yet belongs to the latest text only.
        head = api("doc")["head"]
        page.goto("about:blank")
        page.goto(f"{LOCAL}/?rev={head}")
        box = prose.locator("input[type=checkbox]")
        expect(strip).to_contain_text("This is the latest revision.")
        back.click()
        expect(strip).to_have_count(0)
        box.click()
        expect(box).to_be_checked()
        page.go_back()
        expect(strip).to_be_visible()
        expect(box).to_be_disabled()
        expect(box).not_to_be_checked()
        assert api("doc")["head"] == head, "saved too early to check anything"
        page.goto("about:blank")  # Leaving saves the tick.
        for _ in range(100):
            if api("doc")["head"] != head:
                break
            time.sleep(0.05)
        assert "- [x] Call the printer" in api("doc")["content"]
        ok("a tick that isn't saved yet doesn't show on the linked revision")

        # ---- Hosted ----
        with urllib.request.urlopen(urllib.request.Request(LOCAL, headers={"Accept": "text/html"})) as r:
            html = r.read().decode().replace(
                "<div id=\"app\"></div>", f"<script>window.__VERSO_API__='{HOSTED_DOC}'</script><div id=\"app\"></div>")
        refused, sockets = set(), []

        def answer(route):
            path = route.request.url.removeprefix(HOSTED).split("?")[0]
            if path == HOSTED_DOC or path == f"{HOSTED_DOC}/plan":
                return route.fulfill(body=html, content_type="text/html")
            rev = re.fullmatch(f"{HOSTED_DOC}/api/revisions/(.*)", path)
            if rev and rev[1] in refused:
                return route.fulfill(status=403, json={"error": "Only the owner can read old revisions."})
            if rev and len(rev[1]) != 64:
                return route.fulfill(status=404, json={"error": "not found"})
            if path == f"{HOSTED_DOC}/api/workspace" or path.endswith("/sync-status"):
                return route.fulfill(status=404, json={})
            # Without the page's own headers: `verso serve` refuses another site's Origin.
            response = route.fetch(url=LOCAL + path.removeprefix(HOSTED_DOC), headers={"accept": "*/*"})
            if rev:  # A server that doesn't take `rev` for assets.
                return route.fulfill(json={k: v for k, v in response.json().items() if k != "assets_by_rev"})
            return route.fulfill(response=response)

        context.route(f"{HOSTED}/**", answer)
        context.route_web_socket(re.compile(r"verso\.test"), lambda ws: sockets.append(ws))
        url = f"{HOSTED}{HOSTED_DOC}/plan"
        head = api("doc")["head"]

        page.goto(f"{url}?rev={head[:10]}")
        expect(prose).to_contain_text("LATEST text.")
        # Here that is the named revision; it shows that `no_leaks` would notice.
        assert page.evaluate("window.leaks.length") > 0
        expect(strip).to_contain_text("This is the latest revision.")
        for _ in range(100):
            if sockets:
                break
            page.wait_for_timeout(50)
        sockets[-1].send(json.dumps({"type": "doc", "content": body("PUSHED"), "head": "e" * 64}))
        expect(strip).to_contain_text("There is a newer revision.")
        expect(prose).to_contain_text("LATEST text.")
        shot("hosted-newer")
        page.locator(".topbar").get_by_role("button", name=re.compile("share", re.I)).click()
        page.wait_for_function("window.copied")
        assert page.evaluate("window.copied") == url, page.evaluate("window.copied")
        page.keyboard.press("Escape")
        back.click()
        expect(prose).to_contain_text("PUSHED text.")
        address(url)
        ok("hosted: a push doesn't replace the revision on screen, and Share leaves rev out")

        page.goto(f"{url}?rev={FIRST}")
        shows("FIRST", "Images may be newer than this revision.")
        refused.add(FIRST)
        page.reload()
        expect(error).to_contain_text("Only the owner can read old revisions.")
        no_leaks()
        shot("hosted-refused")
        page.get_by_role("button", name="Open the latest revision").click()
        expect(prose).to_contain_text("LATEST text.")
        address(url)
        ok("hosted: a refused revision gives the server's reason, and offers the latest")

        refused.clear()
        copied = re.compile("^Link to revision [0-9a-f]{8} copied$")
        row = lambda p, message: p.locator(".revision-row").filter(has_text=message)
        copy_in = lambda r: r.get_by_role("button", name="Copy link to this revision")

        # With the keyboard only, for the latest revision, which gets the focus.
        toggle = page.locator(".topbar").get_by_role("button", name=re.compile("histor", re.I))
        toggle.focus()
        page.keyboard.press("Enter")
        latest = page.locator(".revision-row").first
        expect(latest).to_contain_text("current")
        expect(latest.locator(".revision-item")).to_be_focused()
        expect(copy_in(page)).to_have_count(len(api("revisions")))
        page.keyboard.press("Tab")
        expect(copy_in(latest)).to_be_focused()
        shot("hosted-copy-focus")
        page.keyboard.press("Enter")
        expect(page.get_by_role("status").filter(has_text=copied)).to_have_count(1)
        shot("hosted-copied")
        link = page.evaluate("window.copied")
        assert link == f"{url}?rev={head}", link
        address(url)
        expect(strip).to_have_count(0)
        page.goto(link)
        expect(prose).to_contain_text("LATEST text.")
        expect(strip).to_contain_text("This is the latest revision.")
        ok("hosted: the keyboard copies a link to the latest revision, which opens it")

        toggle.click()
        page.evaluate("() => { navigator.clipboard.writeText = async () => { throw new Error('denied'); }; }")
        copy_in(row(page, "first draft")).click()
        by_hand = page.get_by_label("Link to this revision", exact=True)
        expect(by_hand).to_have_value(f"{url}?rev={FIRST}")
        expect(by_hand).to_be_focused()
        shot("hosted-copy-refused")
        selected = "e => e.value.slice(e.selectionStart, e.selectionEnd)"
        assert by_hand.evaluate(selected) == f"{url}?rev={FIRST}"
        page.locator(".sidebar-title").click()
        by_hand.evaluate("e => e.setSelectionRange(0, 0)")
        by_hand.click()
        assert by_hand.evaluate(selected) == f"{url}?rev={FIRST}"
        page.keyboard.press("Shift+Tab")
        by_hand.evaluate("e => e.setSelectionRange(0, 0)")
        page.keyboard.press("Tab")
        expect(by_hand).to_be_focused()
        assert by_hand.evaluate(selected) == f"{url}?rev={FIRST}"
        ok("hosted: a link that can't be copied is shown, and selected whenever the reader goes to it")

        # On a phone, at an address without a name.
        phone = browser.new_context(viewport={"width": 375, "height": 667}, has_touch=True, is_mobile=True,
                                    device_scale_factor=2)
        phone.add_init_script(WATCH)
        phone.add_init_script("navigator.clipboard.writeText = async t => { window.copied = t; };")
        phone.route(f"{HOSTED}/**", answer)
        phone.route_web_socket(re.compile(r"verso\.test"), lambda ws: None)
        page = phone.new_page()
        page.goto(HOSTED + HOSTED_DOC)
        page.locator(".topbar").get_by_role("button", name=re.compile("histor", re.I)).tap()
        button = copy_in(row(page, "first draft"))
        box = button.bounding_box()
        assert box["width"] >= 44 and box["height"] >= 44, box
        button.tap()
        expect(page.get_by_role("status").filter(has_text=copied)).to_have_count(1)
        expect(page.locator(".sidebar")).to_be_visible()
        shot("phone-copied")
        link = page.evaluate("window.copied")
        assert link == f"{HOSTED}{HOSTED_DOC}?rev={FIRST}", link
        page.goto(link)
        expect(page.locator("article.prose")).to_contain_text("FIRST text.")
        expect(page.locator(".revision-strip")).to_contain_text("There is a newer revision.")
        assert page.evaluate("window.leaks") == []
        shot("phone-opened")
        ok("hosted: a tap on a phone copies a link to an old revision, which opens it")
        browser.close()
finally:
    if serve:
        serve.terminate()
        serve.wait()
    shutil.rmtree(HOME, ignore_errors=True)
print("all checks passed")
