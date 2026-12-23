"""Browser check of Home's review list and document controls, against a real daemon.

Not run in CI. Needs Python Playwright (`pip install playwright` and
`playwright install chromium`) and a build with the current SPA embedded:

    just build-all   # or: (cd ui && npm run build) && cargo build --bin verso
    python3 -I ui/e2e/home_controls.py target/debug/verso [screenshot-dir]

The daemon runs on a free port with a state directory of its own. Exits
non-zero on the first failed check.
"""
import hashlib, os, re, shlex, shutil, socket, subprocess, sys, tempfile, time
from playwright.sync_api import expect, sync_playwright

BIN = os.path.abspath(sys.argv[1])
SHOTS = os.path.abspath(sys.argv[2]) if len(sys.argv) > 2 else None
HOME = os.path.realpath(tempfile.mkdtemp(prefix="verso-controls-e2e-"))
DOCS = os.path.join(HOME, "notes")
WAIT = 40_000


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


PORT, SERVE_PORT = free_port(), free_port()
ENV = {**os.environ, "HOME": HOME, "VERSO_HOME": os.path.join(HOME, ".verso"), "VERSO_DAEMON_PORT": str(PORT),
       "VERSO_AUTHOR_NAME": "Ann", "VERSO_AUTHOR_EMAIL": "ann@example.com"}
ENV.pop("VERSO_AGENT", None)


def verso(*args):
    out = subprocess.run([BIN, *args], cwd=HOME, env=ENV, capture_output=True, text=True)
    if out.returncode:
        sys.exit(f"verso {args} failed: {out.stderr}")
    return out.stdout.strip()


def make_doc(name, title, remote=False):
    file = os.path.join(DOCS, f"{name}.md")
    verso("new", file)
    with open(file, "w") as f:
        f.write(f"# {title}\n\n" + "".join(f"Paragraph {i} of {name}.\n\n" for i in range(60)))
    verso("commit", file, "-m", "write")
    if remote:
        verso("remote", file, "add", "origin", f"http://127.0.0.1:{free_port()}", "--doc-id", "abcdefghijkl")
    return file


def snapshot(name):
    """The document's files, except the lock and the config, where pausing is kept."""
    found = {}
    paths = [os.path.join(DOCS, f"{name}.md")]
    for folder, _, files in os.walk(os.path.join(DOCS, f".verso.{name}")):
        paths += [os.path.join(folder, f) for f in files if f not in ("lock", "config.toml")]
    for path in paths:
        with open(path, "rb") as f:
            found[path] = hashlib.sha256(f.read()).hexdigest()
    return found


def ok(what):
    print("ok   " + what, flush=True)


serve = None
try:
    os.makedirs(DOCS)
    plan, shared, spare = make_doc("plan", "Plan"), make_doc("shared", "Shared", remote=True), make_doc("spare", "Spare")
    with sync_playwright() as pw:
        browser = pw.chromium.launch()
        page = browser.new_page(viewport={"width": 1000, "height": 700})
        page.goto(verso("open", "--no-open", DOCS))
        item = lambda title: page.locator(".doc-item").filter(has=page.locator(".title", has_text=re.compile(f"^{title}$")))
        tab = lambda name: page.locator(".views a").filter(has_text=name)
        control = lambda title, name: item(title).get_by_role("button", name=name, exact=True)
        more = lambda title: item(title).locator("button.more").click()

        def shot(name):
            if SHOTS:
                page.screenshot(path=os.path.join(SHOTS, f"{name}.png"))

        expect(item("Plan")).to_have_count(1, timeout=WAIT)
        page.evaluate("window.notReloaded = true")

        # -- Review list
        tab("to review").click()
        expect(page.get_by_text("No unresolved comments")).to_be_visible()
        verso("comment", plan, "add", "--quote", "Paragraph 50 of plan.", "Is this still true?")
        comment = page.locator("a.item").filter(has_text="Is this still true?")
        expect(comment).to_contain_text("Ann commented in Plan", timeout=WAIT)
        verso("suggest", shared, "create", "--line", "103", "A better paragraph.")
        suggestion = page.locator("a.item").filter(has_text="A better paragraph.")
        expect(suggestion).to_contain_text("Ann suggested in Shared", timeout=WAIT)
        expect(tab("to review")).to_contain_text("2")
        expect(page.locator("a.item").first).to_contain_text("A better paragraph.")
        assert page.evaluate("window.notReloaded"), "the page was reloaded"
        ok("new comments and suggestions appear, newest first, without a reload")
        shot("review")

        for link, mark, popover in ((comment, "mark.comment-hl", "Is this still true?"), (suggestion, "mark.suggestion-hl", "A better paragraph.")):
            link.click()
            expect(page.locator(".popover")).to_contain_text(popover, timeout=WAIT)
            expect(page.locator(mark).first).to_be_in_viewport()
            assert page.evaluate("document.querySelector('.content-area').scrollTop") > 300, "didn't scroll"
            shot("opened-" + mark.split(".")[1])
            ok(f"the item opens the document at its {mark}: {page.url.split('#')[1].split('=')[0]}")
            page.go_back()
            expect(tab("to review")).to_have_attribute("aria-current", "page", timeout=WAIT)
        ok("Back leads to the review list")

        verso("comment", plan, "resolve", re.search(r"comment=(.+)", comment.get_attribute("href"))[1])
        expect(comment).to_have_count(0, timeout=WAIT)
        ok("a resolved comment leaves the list")
        tab("documents").click()

        # -- Pin, pause, archive
        before = {name: snapshot(name) for name in ("plan", "shared", "spare")}
        more("Shared")
        control("Shared", "Pin").click()
        expect(item("Shared").locator(".facts")).to_contain_text("pinned", timeout=WAIT)
        expect(control("Shared", "Unpin")).to_be_focused()
        control("Shared", "Pause sync").click()
        expect(item("Shared").locator(".sync")).to_have_text("sync paused", timeout=WAIT)
        shot("controls")
        more("Spare")
        expect(control("Spare", "Pin")).to_have_count(0)
        control("Spare", "Archive").click()
        expect(item("Spare")).to_have_count(0, timeout=WAIT)
        expect(tab("archived")).to_contain_text("1")
        found = subprocess.run([BIN, "search", "Paragraph", "--json"], cwd=HOME, env=ENV, capture_output=True, text=True).stdout
        assert "plan.md" in found and "spare.md" not in found, found
        ok("a document can be pinned, paused and archived, which hides it from search")

        verso("daemon", "restart")
        page.goto(verso("open", "--no-open"))
        expect(item("Shared").locator(".facts")).to_contain_text("pinned", timeout=WAIT)
        expect(item("Shared").locator(".sync")).to_have_text("sync paused")
        expect(item("Spare")).to_have_count(0)
        tab("archived").click()
        shot("archived")
        more("Spare")
        control("Spare", "Unarchive").click()
        expect(tab("archived")).to_contain_text("0", timeout=WAIT)
        tab("documents").click()
        expect(item("Spare")).to_have_count(1)
        ok("all three survive a restart, and archiving can be undone")

        # -- Relocate
        old_url = item("Plan").locator("a.doc-link").get_attribute("href")
        os.makedirs(os.path.join(HOME, "elsewhere"))
        moved = os.path.join(HOME, "elsewhere", "roadmap.md")
        os.rename(plan, moved)
        os.rename(os.path.join(DOCS, ".verso.plan"), os.path.join(HOME, "elsewhere", ".verso.roadmap"))
        verso("daemon", "status")  # Looks at the files now, not at the next sweep.
        expect(tab("not found")).to_contain_text("1", timeout=WAIT)
        tab("not found").click()
        gone = page.locator(".doc-item").filter(has_text="~/notes/plan.md")
        gone.get_by_role("button", name="Relocate…").click()
        expect(gone.locator("input")).to_be_focused()
        # It has no remote to know it by, so Home can't choose the file.
        gone.locator("input").fill("~/elsewhere/roadmap.md")
        gone.get_by_role("button", name="Relocate", exact=True).click()
        expect(gone.get_by_role("alert")).to_contain_text("verso daemon relocate", timeout=WAIT)
        shot("relocate")
        command = re.search(r"`verso (daemon relocate .*?)`", gone.get_by_role("alert").inner_text()).group(1)
        verso(*shlex.split(command))
        expect(gone).to_have_count(0, timeout=WAIT)
        ok("the command that Home shows relocates a document that was never shared")
        page.goto(f"http://127.0.0.1:{PORT}{old_url}")
        expect(page.locator(".prose h1")).to_contain_text("Plan", timeout=WAIT)
        ok("a relocated document opens at its old URL")
        for there, back in ((DOCS, "elsewhere"), (os.path.join(HOME, "elsewhere"), "notes")):
            for name in ("shared.md", ".verso.shared"):
                os.rename(os.path.join(there, name), os.path.join(HOME, back, name))
            verso("daemon", "status")
            page.goto(f"http://127.0.0.1:{PORT}/home#missing")
            gone = page.locator(".doc-item").filter(has_text="shared.md")
            gone.get_by_role("button", name="Relocate…").click(timeout=WAIT)
            gone.locator("input").fill(f"~/{back}/shared.md")
            page.keyboard.press("Enter")
            expect(gone).to_have_count(0, timeout=WAIT)
        ok("Home relocates a shared document by itself")

        # -- Forget
        page.goto(f"http://127.0.0.1:{PORT}/home")
        more("Spare")
        control("Spare", "Forget…").click()
        expect(control("Spare", "Cancel")).to_be_focused()
        shot("forget")
        control("Spare", "Forget").click()
        expect(item("Spare")).to_have_count(0, timeout=WAIT)
        assert snapshot("spare") == before["spare"] and snapshot("shared") == before["shared"], "files changed"
        ok("a forgotten document leaves the list, and no file on disk was changed")
        verso("comment", spare, "add", "Back again")
        expect(item("Spare")).to_have_count(1, timeout=WAIT)
        ok("it is listed again after a command writes to it")

        # -- A single document
        for title in ("Shared", "Spare"):
            more(title)
            control(title, "Forget…").click()
            control(title, "Forget").click()
            expect(item(title)).to_have_count(0, timeout=WAIT)
        page.goto(f"http://127.0.0.1:{PORT}/")
        expect(page.locator(".prose h1")).to_contain_text("Plan", timeout=WAIT)
        page.get_by_title("Home").click()
        expect(item("Plan")).to_have_count(1, timeout=WAIT)
        ok("with one document, `/` opens it, and Home is a click away")

        more("Plan")
        control("Plan", "Archive").click()
        expect(page.get_by_text("All your documents are archived or not found.")).to_be_visible(timeout=WAIT)
        shot("all-archived")
        tab("archived").click()
        control("Plan", "Unarchive").click()
        expect(item("Plan")).to_have_count(0, timeout=WAIT)
        tab("documents").click()
        expect(item("Plan")).to_have_count(1, timeout=WAIT)
        ok("with the only document archived, Home says where it is")

        # -- The review list can't be fetched
        fail_items = lambda route: route.abort() if "recentActivity" in (route.request.post_data or "") else route.continue_()
        page.route("**/graphql", fail_items)
        tab("to review").click()
        page.reload()
        expect(page.get_by_text("Can't load the comments and suggestions. Still trying.")).to_be_visible(timeout=WAIT)
        shot("review-failed")
        page.unroute("**/graphql", fail_items)
        expect(page.locator("a.item, .empty-state").first).not_to_contain_text("Still trying", timeout=WAIT)
        tab("documents").click()
        ok("the review list says so while it can't be fetched, and then recovers")
        verso("open", "--no-open", DOCS)
        expect(item("Shared")).to_have_count(1, timeout=WAIT)

        page.set_viewport_size({"width": 360, "height": 700})
        more("Shared")
        assert page.evaluate("(e => e.scrollWidth <= e.clientWidth)(document.querySelector('.home-view'))"), "scrolls sideways"
        shot("narrow")
        ok("everything fits a narrow screen")
        page.set_viewport_size({"width": 1000, "height": 700})

        serve = subprocess.Popen([BIN, "serve", DOCS, "--no-open", "--port", str(SERVE_PORT), "--strict-port"],
                                 env=ENV, cwd=HOME, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(300):
            with socket.socket() as s:
                if s.connect_ex(("127.0.0.1", SERVE_PORT)) == 0:
                    break
            time.sleep(0.1)
        page.goto(f"http://127.0.0.1:{SERVE_PORT}/home")
        expect(page.locator(".doc-link")).to_have_count(2, timeout=WAIT)
        expect(page.locator(".views, button.more")).to_have_count(0)
        shot("serve")
        ok("Home under `verso serve` is as before")
        browser.close()
finally:
    if serve:
        serve.terminate()
        serve.wait()
    subprocess.run([BIN, "daemon", "stop"], env=ENV, cwd=HOME, capture_output=True)
    shutil.rmtree(HOME, ignore_errors=True)
print("all checks passed")
