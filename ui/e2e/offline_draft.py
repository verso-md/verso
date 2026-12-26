"""Browser regression check for unsaved-edit drafts.

Not run in CI. Needs Python Playwright (`pip install playwright` and
`playwright install chromium`) and a build with the current SPA embedded:

    just build-all   # or: (cd ui && npm run build) && cargo build --bin verso
    python3 -I ui/e2e/offline_draft.py target/debug/verso [port]

It copies examples/demo to a temp dir, serves it on its own port (default
4861, --strict-port), and stops only the server it started. Exits non-zero
on the first failed check.
"""
import os, shutil, subprocess, sys, tempfile, time
from playwright.sync_api import sync_playwright

BIN = os.path.abspath(sys.argv[1])
PORT = int(sys.argv[2]) if len(sys.argv) > 2 else 4861
REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
WORK = tempfile.mkdtemp(prefix="verso-draft-e2e-")
DOC_DIR = os.path.join(WORK, "demo")
shutil.copytree(os.path.join(REPO, "examples", "demo"), DOC_DIR)
DOC = os.path.join(DOC_DIR, "demo.md")
# The demo has no author, and the page would ask for one before the first save.
with open(os.path.join(DOC_DIR, ".verso.demo", "config.toml"), "a") as f:
    f.write('\n[author]\nname = "Test"\nemail = "test@example.com"\n')
URL = f"http://127.0.0.1:{PORT}/"
KEPT = "Unsaved edits kept"
DRAFT_DOT = "[aria-label='unsaved changes kept as a draft']"
DIRTY_DOT = "[aria-label='unsaved changes']"


def start():
    p = subprocess.Popen([BIN, "serve", DOC_DIR, "--no-open", "--port", str(PORT), "--strict-port"],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(2)
    if p.poll() is not None:
        sys.exit(f"verso serve exited (port {PORT} busy?)")
    return p


def check(cond, what):
    print(("ok   " if cond else "FAIL ") + what)
    if not cond:
        raise SystemExit(1)


def toasts(pg):
    return " | ".join(pg.locator(".toast").all_inner_texts())


def drafts(pg):
    return pg.evaluate("Object.keys(localStorage).filter(k => k.startsWith('verso-draft'))")


srv = start()
try:
    with sync_playwright() as pw:
        b = pw.chromium.launch()
        ctx = b.new_context(viewport={"width": 1200, "height": 800})
        pg = ctx.new_page()
        pg.on("dialog", lambda d: d.dismiss())
        pg.goto(URL)
        pg.wait_for_selector(".prose h1")

        # Online: type, click "read". The blur save commits; no "kept" toast.
        pg.click("button[aria-label='Edit']")
        pg.wait_for_selector(".cm-content")
        pg.keyboard.press("ControlOrMeta+End")
        pg.keyboard.type(" ONLINE-695")
        pg.click("button[aria-label='Read']")
        time.sleep(2.5)
        check("ONLINE-695" in open(DOC).read(), "online read: blur save committed the text")
        check(KEPT not in toasts(pg), f"online read: no 'kept' toast (toasts: {toasts(pg)!r})")
        check(drafts(pg) == [], "online read: no draft left")
        check(pg.locator(DRAFT_DOT).count() == 0, "online read: no draft dot")

        # Undo back to the saved text, then "read" before the debounced
        # write runs: the earlier draft must not come back.
        pg.click("button[aria-label='Edit']")
        pg.wait_for_selector(".cm-content")
        pg.keyboard.press("ControlOrMeta+End")
        pg.keyboard.type(" UNDONE-695")
        time.sleep(0.6)
        check(len(drafts(pg)) == 1, "undo: draft written after the typing pause")
        for _ in range(12):
            pg.keyboard.press("ControlOrMeta+z")
        pg.click("button[aria-label='Read']")
        time.sleep(0.5)
        check(drafts(pg) == [], "undo then read: draft cleared")
        pg.click("button[aria-label='Edit']")
        pg.wait_for_selector(".cm-content")
        check("UNDONE-695" not in pg.inner_text(".cm-content"), "undo then edit: undone text not restored")
        pg.click("button[aria-label='Read']")
        time.sleep(0.5)

        # Storage refuses writes: leaving edit mode keeps the text in memory.
        pg.evaluate("() => { window.__realSetItem = Storage.prototype.setItem;"
                    " Storage.prototype.setItem = function () { throw new DOMException('full', 'QuotaExceededError'); }; }")
        pg.click("button[aria-label='Edit']")
        pg.wait_for_selector(".cm-content")
        srv.terminate(); srv.wait(); time.sleep(3)
        pg.click(".cm-content")
        pg.keyboard.press("ControlOrMeta+End")
        pg.keyboard.type(" NOSTORE-695")
        pg.click("button[aria-label='Read']")
        time.sleep(0.5)
        time.sleep(2)  # a blur save may be failing against the stopped server
        check("can't store them" in toasts(pg) and KEPT + "." not in toasts(pg),
              f"no storage: one warning toast (toasts: {toasts(pg)!r})")
        check(pg.locator(DRAFT_DOT).count() == 1, "no storage: draft dot")
        srv = start()
        time.sleep(3)
        pg.click("button[aria-label='Edit']")
        pg.wait_for_selector(".cm-content")
        check("NOSTORE-695" in pg.inner_text(".cm-content"), "no storage: text back on re-entering edit mode")
        pg.keyboard.press("ControlOrMeta+s"); time.sleep(0.5)
        pg.keyboard.press("Enter"); time.sleep(2)
        check("NOSTORE-695" in open(DOC).read(), "no storage: saves after reconnect")
        pg.evaluate("() => { Storage.prototype.setItem = window.__realSetItem; }")
        pg.click("button[aria-label='Read']")
        time.sleep(0.5)

        # Offline: type, click "read", reload, reconnect, edit, save.
        pg.click("button[aria-label='Edit']")
        pg.wait_for_selector(".cm-content")
        srv.terminate(); srv.wait(); time.sleep(3)
        pg.click(".cm-content")
        pg.keyboard.press("ControlOrMeta+End")
        pg.keyboard.type("\n\nOFFLINE-695")
        pg.click("button[aria-label='Read']")
        time.sleep(1.5)
        check(KEPT in toasts(pg), "offline read: 'kept' toast")
        check(pg.locator(DRAFT_DOT).count() == 1, "offline read: draft dot in reading mode")
        try:
            pg.reload(timeout=5000)
        except Exception:
            pass  # the server is down; the page can't load
        srv = start()
        pg.goto(URL)
        pg.wait_for_selector(".prose h1")
        time.sleep(1.5)
        check(pg.locator(DRAFT_DOT).count() == 1, "after reload + reconnect: draft dot")
        pg.click("button[aria-label='Edit']")
        pg.wait_for_selector(".cm-content")
        time.sleep(0.5)
        check("OFFLINE-695" in pg.inner_text(".cm-content"), "edit again: offline text restored")
        check(pg.locator(DIRTY_DOT).count() == 1, "edit again: dirty dot")
        pg.keyboard.press("ControlOrMeta+s"); time.sleep(0.5)
        pg.keyboard.press("Enter"); time.sleep(2)
        check("OFFLINE-695" in open(DOC).read(), "save after reconnect: text in the file")
        check(pg.locator(DIRTY_DOT).count() == 0, "save after reconnect: dirty dot clear")
        check(drafts(pg) == [], "save after reconnect: no draft left")

        # Two tabs of the same document, both offline: neither overwrites
        # the other's text, and both end up committed.
        if pg.locator("button[aria-label='Read']").count():
            pg.click("button[aria-label='Read']")
        pg2 = ctx.new_page()
        pg2.on("dialog", lambda d: d.dismiss())
        pg2.goto(URL)
        pg2.wait_for_selector(".prose h1")
        for p in (pg, pg2):
            p.click("button[aria-label='Edit']")
            p.wait_for_selector(".cm-content")
        srv.terminate(); srv.wait(); time.sleep(3)
        pg.bring_to_front(); pg.click(".cm-content")
        pg.keyboard.press("ControlOrMeta+Home"); pg.keyboard.type("T1TEXT\n\n")
        pg2.bring_to_front(); pg2.click(".cm-content")
        pg2.keyboard.press("ControlOrMeta+End"); pg2.keyboard.type("\n\nT2TEXT")
        for p in (pg, pg2):
            p.bring_to_front(); p.click("button[aria-label='Read']")
        time.sleep(1)
        check(len(drafts(pg)) == 2, f"two tabs: two drafts kept (keys: {drafts(pg)})")
        srv = start()
        time.sleep(3)
        pg.bring_to_front()
        pg.click("button[aria-label='Edit']")
        pg.wait_for_selector(".cm-content")
        time.sleep(0.3)
        text = pg.inner_text(".cm-content")
        check("T1TEXT" in text and "T2TEXT" not in text, "two tabs: tab 1 reopens its own text")
        check("Another tab left a draft" in toasts(pg), f"two tabs: says another draft waits (toasts: {toasts(pg)!r})")
        pg.keyboard.press("ControlOrMeta+s"); time.sleep(0.5)
        pg.keyboard.press("Enter"); time.sleep(2)
        pg.click("button[aria-label='Read']"); time.sleep(0.5)
        check(pg.locator(DRAFT_DOT).count() == 1, "two tabs: dot still shows tab 2's draft")
        pg.click("button[aria-label='Edit']")
        pg.wait_for_selector(".cm-content")
        time.sleep(0.3)
        check("T2TEXT" in pg.inner_text(".cm-content"), "two tabs: tab 2's text opens next")
        check("older revision" in toasts(pg), f"two tabs: says it was made on an older revision (toasts: {toasts(pg)!r})")
        pg.keyboard.press("ControlOrMeta+s"); time.sleep(0.5)
        pg.keyboard.press("Enter"); time.sleep(2)
        body = open(DOC).read()
        check("T1TEXT" in body and "T2TEXT" in body, "two tabs: both texts committed")
        check(drafts(pg) == [], "two tabs: no drafts left")

        # Tab 2 opens tab 1's draft while tab 1's editor is still open, then
        # deletes it. Tab 1's stored copy must survive, so a reload there
        # still restores it.
        pg.bring_to_front()
        if pg.locator("button[aria-label='Read']").count():
            pg.click("button[aria-label='Read']")
            time.sleep(0.5)
        pg.click("button[aria-label='Edit']")
        pg.wait_for_selector(".cm-content")
        srv.terminate(); srv.wait(); time.sleep(3)
        # Tab 1 would autosave on blur once the server is back; keep its
        # editor open and unsaved by failing its saves for now.
        def block_save(route):
            if route.request.method == "POST":
                route.abort()
            else:
                route.continue_()
        pg.route("**/api/doc*", block_save)
        pg.click(".cm-content")
        pg.keyboard.press("ControlOrMeta+End"); pg.keyboard.type(" LIVEA")
        time.sleep(0.6)
        srv = start()
        time.sleep(3)
        pg2.bring_to_front()
        pg2.click("button[aria-label='Edit']")
        pg2.wait_for_selector(".cm-content")
        time.sleep(0.3)
        check("LIVEA" in pg2.inner_text(".cm-content"), "live tab: tab 2 opens tab 1's draft")
        # Delete the restored text (undo can't: it is the editor's starting
        # text), leaving tab 2 clean, so its own copy is dropped.
        pg2.keyboard.press("ControlOrMeta+End")
        for _ in range(len(" LIVEA")):
            pg2.keyboard.press("Backspace")
        pg2.click("button[aria-label='Read']")
        time.sleep(0.5)
        check(len(drafts(pg)) == 1, f"live tab: tab 1's draft survives (keys: {drafts(pg)})")
        check("LIVEA" not in open(DOC).read(), "live tab: tab 1's text not saved yet")
        pg.unroute("**/api/doc*")
        pg.bring_to_front()
        pg.reload()
        pg.wait_for_selector(".prose h1")
        time.sleep(1)
        pg.click("button[aria-label='Edit']")
        pg.wait_for_selector(".cm-content")
        time.sleep(0.3)
        check("LIVEA" in pg.inner_text(".cm-content"), "live tab: tab 1 restores it after a reload")
        pg.keyboard.press("ControlOrMeta+s"); time.sleep(0.5)
        pg.keyboard.press("Enter"); time.sleep(2)
        check("LIVEA" in open(DOC).read(), "live tab: saved")
        check(drafts(pg) == [], f"live tab: copied-from slot released after the save (keys: {drafts(pg)})")
        b.close()
finally:
    srv.terminate(); srv.wait()
    shutil.rmtree(WORK, ignore_errors=True)
