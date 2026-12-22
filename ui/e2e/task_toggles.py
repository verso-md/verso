"""Browser check for ticking task-list items, on a phone-sized touch screen.

Not run in CI. Needs Python Playwright (`pip install playwright` and
`playwright install chromium`) and a build with the current SPA embedded:

    just build-all   # or: (cd ui && npm run build) && cargo build --workspace
    python3 -I ui/e2e/task_toggles.py target/debug [first-port] [screenshot-dir]

Runs against `verso serve`, and also against a hosted server if VERSO_E2E_SERVER is
the path of one's binary. It uses ports 4871 and 4872 by default and a temp dir, and stops only the servers it started.
Exits non-zero on the first failed check.
"""
import json, os, shutil, subprocess, sys, tempfile, threading, time, traceback, urllib.request
from concurrent.futures import ThreadPoolExecutor
from playwright.sync_api import sync_playwright

BINS = os.path.abspath(sys.argv[1])
SERVER = os.environ.get("VERSO_E2E_SERVER")
PORT = int(sys.argv[2]) if len(sys.argv) > 2 else 4871
SHOTS = os.path.abspath(sys.argv[3]) if len(sys.argv) > 3 else None
WORK = tempfile.mkdtemp(prefix="verso-tasks-e2e-")
ENV = {**os.environ, "HOME": WORK, "VERSO_HOME": os.path.join(WORK, "home"),
       "VERSO_DATA": os.path.join(WORK, "data"), "VERSO_BIND": f"127.0.0.1:{PORT + 1}",
       "GIT_CONFIG_GLOBAL": "/dev/null"}
MD = """# Packing 🧳

For the **Warsaw** trip.

- [ ] passport
- [ ] socks
- [x] map
  1. [ ] 靴下🧦 nested
- [ ] socks

> * [ ] quoted

+ [X] loose one

+ [ ] loose two

```mermaid
graph TD; A-->B
```
"""
# As deep as a list numbered in the hundreds, so that a nested box is under its parent's text.
INDENT = ".prose li li { margin-inline-start: 24px !important }"
# A point both on the third box's item text and in the 44px hit area of the box nested in it.
UNDER_NESTED = """() => {
    const boxes = document.querySelectorAll('.prose .task-check > input');
    const parent = boxes[2].closest('li'), box = boxes[3].getBoundingClientRect();
    const left = box.right - 44, right = box.right, top = box.top - 12;
    const range = document.createRange();
    const walker = document.createTreeWalker(parent, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
        if (node.parentElement.closest('li') !== parent || !node.textContent.trim()) continue;
        range.selectNodeContents(node);
        for (const r of range.getClientRects()) {
            const x = (Math.max(r.left, left) + Math.min(r.right, right)) / 2;
            const y = (Math.max(r.top, top) + r.bottom) / 2;
            if (x > r.left && x < r.right && x > left && x < right && y > top && y < r.bottom) return [x, y];
        }
    }
    return null }"""
procs = []


def check(cond, what):
    print(f"{'ok  ' if cond else 'FAIL'} {threading.current_thread().name}: {what}", flush=True)
    if not cond:
        raise SystemExit(1)


def until(fn, what, timeout=15):
    end = time.time() + timeout
    while time.time() < end:
        try:
            if fn():
                return check(True, what)
        except Exception as e:  # a server still starting
            last = e
        time.sleep(0.05)
    check(False, what)


def run(*args):
    # Only for these commands: a configured author would keep the UI from asking.
    env = {**ENV, "VERSO_AUTHOR_NAME": "Setup", "VERSO_AUTHOR_EMAIL": "setup@example.com"}
    r = subprocess.run([os.path.join(BINS, "verso"), *args], env=env, capture_output=True, text=True, cwd=WORK)
    if r.returncode:
        sys.exit(f"verso {' '.join(args)}: {r.stderr}")
    return r.stdout


def get(url):
    return json.load(urllib.request.urlopen(url, timeout=5))


def api(base, path):
    return get(f"{base}/api/{path}")


def post(base, path, body):
    req = urllib.request.Request(f"{base}/api/{path}", json.dumps(body).encode(), {"Content-Type": "application/json"})
    return json.load(urllib.request.urlopen(req, timeout=5))


def edit_doc(base, change):
    d = api(base, "doc")
    return post(base, "doc", {"content": change(d["content"]), "base_rev": d["head"]})


def head_message(base):
    head = api(base, "doc")["head"]
    return next(r["message"] for r in api(base, "revisions") if r["rev_id"] == head)


def blur(page):
    page.evaluate("window.dispatchEvent(new Event('blur'))")


def scenario(browser, name, base):
    ctx = browser.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2,
                              is_mobile=True, has_touch=True)
    page = ctx.new_page()
    errors = []
    page.on("pageerror", lambda e: errors.append(str(e)))
    posts = []
    page.on("request", lambda r: posts.append(r) if r.method == "POST" else None)
    page.goto(base)
    boxes = page.locator(".prose input[type=checkbox]")
    page.wait_for_selector(".mermaid-diagram svg")
    count = lambda: len(api(base, "revisions"))
    content = lambda: api(base, "doc")["content"]
    saving = page.get_by_text("Saving…", exact=True)

    def shot(label):
        if SHOTS:
            os.makedirs(SHOTS, exist_ok=True)
            page.evaluate("Promise.all(document.getAnimations().map(a => a.finished.catch(() => {})))")
            page.screenshot(path=os.path.join(SHOTS, f"{name}-{label}.png"))

    check(boxes.count() == 8 and all(boxes.nth(i).is_enabled() for i in range(8)), "every box can be clicked")
    shot("1-unticked")

    # Undone before the flush: nothing sent.
    start = count()
    boxes.nth(0).tap()
    check(boxes.nth(0).is_checked() and saving.is_visible(), "a tap ticks at once and shows Saving…")
    boxes.nth(0).tap()
    check(not boxes.nth(0).is_checked() and saving.count() == 0, "a second tap cancels it")
    blur(page)
    check(not posts, "and sends nothing")

    # First batch: the second "socks", after the real 10 seconds; no identity yet.
    svg = page.evaluate("() => { window.svg = document.querySelector('.mermaid-diagram svg'); return !!window.svg }")
    scroll = page.evaluate("document.querySelector('.content-area').scrollTop")
    t0 = time.time()
    boxes.nth(4).tap()
    check(page.locator(".tooltip").count() == 0 and page.locator(".popover").count() == 0, "no comment UI opens")
    form = page.locator(".task-identity")
    form.wait_for(timeout=15000)
    check(9.5 < time.time() - t0 < 13, "the identity form appears when the batch is due")
    check(not posts and boxes.nth(4).is_checked(), "and the tick waits for it")
    shot("2-identity")
    boxes.nth(5).tap()
    check(boxes.nth(5).is_checked(), "ticking goes on meanwhile")
    form.get_by_label("Name").fill("Ann Example")
    form.get_by_label("Email").fill("ann@example.com")
    form.get_by_role("button", name="Save").tap()
    until(lambda: count() == start + 1, "one revision for the batch")
    want = MD.replace("nested\n- [ ] socks", "nested\n- [x] socks").replace("[ ] quoted", "[x] quoted")
    check(content() == want, "the second of two identical items changed, not the first")
    check(head_message(base) == "Check 2 items", "with the counted message")
    head = api(base, "doc")["head"]
    who = next(r["contributor"] for r in api(base, "revisions") if r["rev_id"] == head)
    check(any(c["id"] == who and c["name"] == "Ann Example" for c in api(base, "contributors")), "attributed to the entered name")
    page.locator(".saved-notice", has_text="Saved").wait_for()
    shot("4-saved")
    check(svg and page.evaluate("document.querySelector('.mermaid-diagram svg') === window.svg"), "saving ticks doesn't render the page again")
    check(page.evaluate("document.querySelector('.content-area').scrollTop") == scroll, "or scroll it")

    # Every other kind of item, one at a time.
    for i, (old, new, message) in enumerate([
        (0, ("[ ] passport", "[x] passport"), 'Check "passport"'),
        (3, ("[ ] 靴下", "[x] 靴下"), 'Check "靴下🧦 nested"'),
        (6, ("[X] loose one", "[ ] loose one"), 'Uncheck "loose one"'),
        (7, ("[ ] loose two", "[x] loose two"), 'Check "loose two"'),
    ]):
        boxes.nth(old).tap()
        if i == 0:
            check(saving.is_visible(), "Saving… shows")
            shot("3-saving")
        blur(page)
        want = want.replace(*new)
        until(lambda: content() == want, f"{message}: saved on blur")
        check(head_message(base) == message, "and described")
        saving.wait_for(state="detached")

    # A live update elsewhere keeps the pending tick on its item.
    boxes.nth(1).tap()
    edit_doc(base, lambda c: c.replace("For the", "New line.\n\nFor the"))
    page.get_by_text("New line.").wait_for()
    check(boxes.nth(1).is_checked() and saving.is_visible(), "a live update keeps the pending tick")
    blur(page)
    want = want.replace("For the", "New line.\n\nFor the").replace("[ ] socks", "[x] socks", 1)
    until(lambda: content() == want, "which is then saved on top of it")
    saving.wait_for(state="detached")

    # Failure, then Retry.
    page.route("**/api/doc/edits", lambda r: r.abort())
    boxes.nth(0).tap()
    blur(page)
    retry = page.locator(".toast").get_by_role("button", name="Retry")
    retry.wait_for()
    check(boxes.nth(0).is_checked() and saving.count() == 0, "a failed save puts the box back")
    check(page.locator(".saved-notice").count() == 0, "and doesn't say Saved")
    shot("5-failed")
    page.unroute("**/api/doc/edits")
    retry.tap()
    want = want.replace("[x] passport", "[ ] passport")
    until(lambda: content() == want, "Retry saves it")
    saving.wait_for(state="detached")

    # The item changes on the server while this tab hears nothing of it.
    page.route("**/api/doc/edits", lambda r: (
        edit_doc(base, lambda c: c.replace("[ ] passport", "[ ] visa")), r.continue_()))
    boxes.nth(0).tap()
    blur(page)
    page.locator(".toast", has_text="1 item was changed by someone else").wait_for()
    want = want.replace("[ ] passport", "[ ] visa")
    check(content() == want, "a rejected edit changes nothing and says why")
    page.get_by_text("visa").wait_for()
    check(not boxes.nth(0).is_checked(), "and the box goes back")
    page.unroute("**/api/doc/edits")

    # The nested box's hit area reaches over its parent's text; a tap there ticks neither.
    page.add_style_tag(content=INDENT)
    point = page.evaluate(UNDER_NESTED)
    check(point is not None, "the nested box's hit area overlaps its parent's text")
    n = [boxes.nth(i).is_checked() for i in range(8)]
    # Not a touch: Chrome moves one this close to a box onto it.
    page.mouse.click(*point)
    page.wait_for_timeout(100)
    check([boxes.nth(i).is_checked() for i in range(8)] == n, "a tap on the parent's text there ticks nothing")

    # A comment from one item into the next, so its quote includes a marker, stays on its text across a toggle.
    d = api(base, "doc")
    chars, quote = d["content"], "map\n  1. [x] 靴下🧦 nested"
    at = chars.index(quote)
    post(base, "comments", {"body": "which one?", "anchor": {
        "rev": d["head"], "start": at, "end": at + len(quote), "exact": quote,
        "prefix": chars[max(0, at - 64):at], "suffix": chars[at + len(quote):][:64]}})
    marks = page.locator("mark.comment-hl")
    marks.first.wait_for()
    before = marks.all_inner_texts()
    boxes.nth(3).tap()
    check(page.locator(".popover").count() == 0, "ticking inside a comment's text doesn't open it")
    blur(page)
    want = want.replace("[x] 靴下", "[ ] 靴下")
    until(lambda: content() == want, "the commented item is saved")
    saving.wait_for(state="detached")
    page.reload()
    marks.first.wait_for()
    # The highlights fill in as the page settles after loading.
    until(lambda: marks.all_inner_texts() == before, f"and the comment is still on it: {before}")

    # 44px hit area; item text still opens the comment instead of ticking.
    area = page.evaluate("""() => { const s = getComputedStyle(document.querySelector('.task-check'), '::after');
        const b = document.querySelector('.task-check input').getBoundingClientRect(); return [s.width, s.height, b.width, b.height] }""")
    check(area == ["44px", "44px", 20, 20], "20px boxes with a 44px hit area")
    b = boxes.nth(0).bounding_box()
    page.touchscreen.tap(b["x"] - 10, b["y"] + 10)
    check(boxes.nth(0).is_checked(), "a tap beside the box ticks it")
    n = [boxes.nth(i).is_checked() for i in range(8)]
    marks.first.tap()
    page.locator(".popover").first.wait_for()
    check([boxes.nth(i).is_checked() for i in range(8)] == n, "a tap on the text does not")
    page.keyboard.press("Escape")
    # Highlights and links are above a nested box's hit area, and get the taps there.
    page.add_style_tag(content=INDENT)
    point = page.evaluate(UNDER_NESTED)
    check(point is not None, "the nested box's hit area overlaps its parent's highlighted text")
    page.mouse.click(*point)
    page.locator(".popover").first.wait_for()
    check([boxes.nth(i).is_checked() for i in range(8)] == n, "a tap on the highlight there opens it and ticks nothing")
    page.keyboard.press("Escape")
    check(page.evaluate("""([x, y]) => {
        const mark = document.elementFromPoint(x, y).closest('mark'), link = document.createElement('a');
        link.href = '#'; mark.replaceWith(link); link.append(...mark.childNodes);
        return document.elementFromPoint(x, y) === link }""", point), "and so does a link")
    page.reload()
    marks.first.wait_for()

    # Edit mode flushes and has no boxes.
    page.get_by_role("button", name="Edit", exact=True).tap()
    want = want.replace("[ ] visa", "[x] visa")
    until(lambda: content() == want, "entering edit mode saves pending ticks")
    page.wait_for_function("document.querySelector('.cm-content')?.textContent.includes('[x] visa')")
    check(boxes.count() == 0, "edit mode shows source, not boxes")
    page.get_by_role("button", name="Read", exact=True).tap()

    # Hidden, then closing.
    boxes.nth(0).tap()
    page.evaluate("""() => { Object.defineProperty(document, 'hidden', { configurable: true, get: () => true });
        document.dispatchEvent(new Event('visibilitychange')) }""")
    want = want.replace("[x] visa", "[ ] visa")
    until(lambda: content() == want, "hiding the tab saves pending ticks")
    page.reload()
    boxes.nth(2).tap()
    page.goto("about:blank")
    want = want.replace("[x] map", "[ ] map")
    until(lambda: content() == want, "leaving the page saves pending ticks")

    check(errors == [], f"no page errors {errors}")
    ctx.close()

    # A document that can't be edited, and a narrow mouse-driven view of it.
    ctx = browser.new_context(viewport={"width": 1000, "height": 700})
    page = ctx.new_page()
    read_only = {**api(base, "doc"), "read_only": True}
    page.route("**/api/doc", lambda r: r.fulfill(json=read_only))
    page.goto(base)
    first = page.locator(".prose input[type=checkbox]").first
    first.wait_for()
    check(first.is_disabled() and page.locator(".task-check").first.get_attribute("title") == "Read-only document",
          "a read-only document's boxes are disabled, with a tooltip")
    ctx.close()


def dismissed(browser, base):
    """Dismissing the prompt saves anonymously, and it doesn't come back."""
    ctx = browser.new_context(viewport={"width": 1200, "height": 700})
    page = ctx.new_page()
    page.goto(base)
    boxes = page.locator(".prose input[type=checkbox]")
    boxes.first.wait_for()
    start = len(api(base, "revisions"))
    for i in range(2):
        boxes.nth(1).focus()
        page.keyboard.press("Space")
        blur(page)
        if i == 0:
            page.get_by_role("button", name="Stay anonymous").click()
        until(lambda: len(api(base, "revisions")) == start + i + 1, "saved" if i == 0 else "saved without asking again")
        page.get_by_text("Saving…", exact=True).wait_for(state="detached")
    check(page.locator(".task-identity").count() == 0, "no prompt left")
    check(boxes.nth(1).evaluate("e => e === document.activeElement"), "keyboard focus stays on the box")

    # Edit waits for a tick being saved; opening Compare meanwhile calls it off.
    held = []
    page.route("**/api/doc/edits", lambda r: held.append(r))
    page.get_by_role("button", name="History", exact=True).click()
    boxes.nth(1).click()
    page.get_by_role("button", name="Edit", exact=True).click()
    page.wait_for_timeout(100)
    check(len(held) == 1 and page.locator(".cm-content").count() == 0, "edit mode waits for the save")
    page.get_by_role("button", name="compare", exact=True).click()
    held[0].continue_()
    page.get_by_text("Saving…", exact=True).wait_for(state="detached")
    page.get_by_role("button", name="back to doc").click()
    boxes.first.wait_for()
    page.wait_for_timeout(100)
    check(page.locator(".cm-content").count() == 0, "and doesn't open after a switch to Compare")
    page.close()

    # A tick lands but its answer is lost, with no live updates: an untick made meanwhile is still saved.
    page = ctx.new_page()
    page.add_init_script("localStorage.setItem('contributorIdentity', JSON.stringify({ name: 'Ann', email: 'ann@x.org' }))")
    page.route_web_socket("**/*", lambda ws: None)
    held = []
    page.route("**/api/doc/edits", lambda r: r.continue_() if held else held.append(r))
    page.goto(base)
    boxes = page.locator(".prose input[type=checkbox]")
    boxes.first.wait_for()
    before = api(base, "doc")["content"]
    was = boxes.nth(1).is_checked()
    boxes.nth(1).click()
    blur(page)
    page.wait_for_timeout(100)
    boxes.nth(1).click()
    blur(page)
    check(len(held) == 1, "the untick waits for the tick")
    request = held[0].request
    urllib.request.urlopen(urllib.request.Request(request.url, request.post_data.encode(),
                                                  {"Content-Type": "application/json"}), timeout=10).read()
    check(api(base, "doc")["content"] != before, "the tick lands")
    held[0].abort()
    page.get_by_text("Saving…", exact=True).wait_for(state="detached")
    check(api(base, "doc")["content"] == before and boxes.nth(1).is_checked() == was, "and the untick is saved after it")
    check(page.locator(".toast").count() == 0, "with nothing to retry")
    ctx.close()


try:
    doc = os.path.join(WORK, "trip.md")
    with open(doc, "w") as f:
        f.write(MD)
    run("new", "trip.md")
    run("commit", "trip.md", "-m", "start")
    # `new` records the author in the document; without one, the UI has to ask.
    config = os.path.join(WORK, ".verso.trip", "config.toml")
    text = open(config).read()
    check("[author]" in text, "the document has an author to remove")
    with open(config, "w") as f:
        f.write(text.split("[author]")[0])
    log = open(os.path.join(WORK, "servers.log"), "w")
    if SERVER:
        procs.append(subprocess.Popen([SERVER], env=ENV, stdout=log, stderr=log, cwd=WORK))
    procs.append(subprocess.Popen([os.path.join(BINS, "verso"), "serve", "trip.md", "--no-open", "--port", str(PORT),
                                   "--strict-port"], env=ENV, stdout=log, stderr=log, cwd=WORK))
    local, hosted = f"http://127.0.0.1:{PORT}", f"http://127.0.0.1:{PORT + 1}"
    until(lambda: api(local, "doc"), "verso serve is up")
    if SERVER:
        until(lambda: urllib.request.urlopen(hosted, timeout=5), "the hosted server is up")
    # Two hosted copies, created the way `verso share` does, from separate documents.
    ids = []
    for stem in ("one", "two") if SERVER else ():
        shutil.copy(doc, os.path.join(WORK, f"{stem}.md"))
        run("new", f"{stem}.md")
        run("commit", f"{stem}.md", "-m", "start")
        url = run("share", f"{stem}.md", "--server", hosted, "--yes")
        ids.append(url.split(f"{hosted}/d/")[1].split("/")[0].strip())

    def in_browser(name, fn, *args):
        threading.current_thread().name = name
        with sync_playwright() as p:
            browser = p.chromium.launch()
            fn(browser, *args)
            browser.close()

    # Separate documents, so they can run at the same time.
    with ThreadPoolExecutor(3) as pool:
        runs = [
            pool.submit(in_browser, "local", scenario, "local", local),
        ]
        if SERVER:
            runs.append(pool.submit(in_browser, "hosted", scenario, "hosted", f"{hosted}/d/{ids[0]}"))
            runs.append(pool.submit(in_browser, "anonymous", dismissed, f"{hosted}/d/{ids[1]}"))
    for failed in [r.exception() for r in runs if r.exception()]:
        traceback.print_exception(failed, limit=-1 if isinstance(failed, SystemExit) else None)
    if any(r.exception() for r in runs):
        sys.exit(1)
    print("all checks passed")
finally:
    for p in procs:
        p.terminate()
    for p in procs:
        try:
            p.wait(timeout=10)
        except subprocess.TimeoutExpired:
            p.kill()
    shutil.rmtree(WORK, ignore_errors=True)
