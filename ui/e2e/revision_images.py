"""Browser check that an old revision is shown with its own images, against a real
`verso serve`.

Not run in CI. Needs the same as revision_links.py:

    just build-all   # or: (cd ui && npm run build) && cargo build --bin verso
    python3 -I ui/e2e/revision_images.py target/debug/verso [screenshot-dir]

Each version of an image has another width, which tells which one is on screen. For the
hosted half, Playwright answers for `https://verso.test/d/<doc_id>`, as a server that
takes `rev` at an asset's address and as one that ignores it. Exits non-zero on the
first failed check.
"""
import hashlib, json, os, re, shutil, socket, subprocess, sys, tempfile, time, urllib.request
from playwright.sync_api import expect, sync_playwright

BIN = os.path.abspath(sys.argv[1])
SHOTS = os.path.abspath(sys.argv[2]) if len(sys.argv) > 2 else None
HOME = os.path.realpath(tempfile.mkdtemp(prefix="verso-revimages-e2e-"))
DOC = os.path.join(HOME, "plan.md")
HOSTED = "https://verso.test"
HOSTED_DOC = "/d/abcdefghijkl"
ENV = {**os.environ, "HOME": HOME, "VERSO_HOME": os.path.join(HOME, ".verso"),
       "VERSO_AUTHOR_NAME": "Ann", "VERSO_AUTHOR_EMAIL": "ann@example.com"}
ENV.pop("VERSO_AGENT", None)
NOTICE = "Images may be newer than this revision."


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def verso(*args):
    out = subprocess.run([BIN, *args], cwd=HOME, env=ENV, capture_output=True, text=True)
    if out.returncode:
        sys.exit(f"verso {args} failed: {out.stderr}")


def svg(width):
    color = f"hsl({width * 7 % 360} 60% 45%)"
    return (f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="40"><rect width="{width}" height="40" '
            f'fill="{color}"/><text x="6" y="26" fill="#fff">{width}</text></svg>')


def image(name, width):
    with open(os.path.join(HOME, "assets", f"{name}.svg"), "w") as f:
        f.write(svg(width))


def commit(names, message):
    with open(DOC, "w") as f:
        f.write("# Plan\n\n" + "".join(f"![{n}](assets/{n}.svg)\n\n" for n in names))
    verso("commit", DOC, "-m", message)


def ok(what):
    print("ok   " + what, flush=True)


PORT = free_port()
LOCAL = f"http://127.0.0.1:{PORT}"
servers = []


def api(path, base=LOCAL):
    with urllib.request.urlopen(f"{base}/api/{path}") as r:
        return json.load(r)


def start(path, port):
    servers.append(subprocess.Popen([BIN, "serve", path, "--no-open", "--port", str(port), "--strict-port"], env=ENV,
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
    for _ in range(100):
        try:
            return api("doc", f"http://127.0.0.1:{port}")
        except OSError:
            time.sleep(0.1)
    sys.exit("verso serve didn't start")


try:
    verso("new", DOC)
    os.makedirs(os.path.join(HOME, "assets"))
    for name, width in [("chart", 110), ("gone", 130), ("before", 150), ("lost", 170)]:
        image(name, width)
    commit(["chart", "gone", "before", "lost"], "first")
    image("chart", 210)
    commit(["chart", "gone", "before", "lost"], "same text")
    os.rename(os.path.join(HOME, "assets", "before.svg"), os.path.join(HOME, "assets", "after.svg"))
    os.remove(os.path.join(HOME, "assets", "gone.svg"))
    image("lost", 270)
    commit(["chart", "after", "lost"], "latest")
    os.remove(os.path.join(HOME, ".verso.plan", "asset-blobs", hashlib.sha256(svg(170).encode()).hexdigest()))
    image("chart", 310)  # Not committed.
    page_path = f"/d/{start(DOC, PORT)['local_id']}"
    revs = {r["message"]: r["rev_id"] for r in api("revisions")}
    # Two documents that share an assets directory. `/assets/` is alpha's, the default one.
    pair = os.path.join(HOME, "pair")
    os.makedirs(os.path.join(pair, "assets"))
    for stem in ["alpha", "beta"]:
        verso("new", os.path.join(pair, f"{stem}.md"))
    with open(os.path.join(pair, "beta.md"), "w") as f:
        f.write("# Beta\n\n![shared](/assets/shared.svg)\n")
    for width in [410, 430]:
        with open(os.path.join(pair, "assets", "shared.svg"), "w") as f:
            f.write(svg(width))
        verso("commit", os.path.join(pair, "beta.md"), "-m", f"{width} wide")
    pair_port = free_port()
    PAIR = f"http://127.0.0.1:{pair_port}"
    assert start(pair, pair_port)["filename"] == "alpha.md"

    with sync_playwright() as pw:
        browser = pw.chromium.launch()
        context = browser.new_context(viewport={"width": 1000, "height": 700})
        page = context.new_page()
        page.set_default_timeout(10_000)
        expect.set_options(timeout=10_000)
        strip, prose = page.locator(".revision-strip"), page.locator("article.prose")
        back = page.get_by_role("button", name="Back to latest")

        def shot(name):
            if SHOTS:
                os.makedirs(SHOTS, exist_ok=True)
                page.screenshot(path=os.path.join(SHOTS, f"{name}.png"))

        def images(expected, note="image not available for this revision"):
            """Wait for exactly these images: name -> width, or None for the placeholder."""
            now = """() => Object.fromEntries([...document.querySelectorAll('article.prose img')].map(i =>
                [i.alt, i.dataset.missing !== undefined ? null : i.complete ? i.naturalWidth : 'loading']))"""
            for _ in range(100):
                found = page.evaluate(now)
                if found == expected:
                    break
                page.wait_for_timeout(50)
            assert found == expected, f"{page.url}: {found}, not {expected}"
            missing = [n for n, w in expected.items() if w is None]
            expect(prose.locator(".img-missing")).to_have_count(len(missing))
            for name in missing:
                expect(prose.locator(f".img-missing[data-label='{note}: {name}.svg']")).to_be_visible()

        def pick(message):
            page.locator(".revision-item").filter(has_text=message).click()
            expect(strip).to_contain_text(message)

        # ---- Local, at both addresses of the document ----
        for base in ["/", page_path]:
            image("chart", 310)
            page.goto(LOCAL + base)
            images({"chart": 310, "after": 150, "lost": 270})
            history = page.locator(".topbar").get_by_role("button", name=re.compile("histor", re.I))
            if not page.locator(".revision-item").count():
                history.click()
            pick("first")
            images({"chart": 110, "gone": 130, "before": 150, "lost": None})
            expect(strip).not_to_contain_text("Images")
            shot("old-revision" + ("" if base == "/" else "-d"))
            pick("same text")
            images({"chart": 210, "gone": 130, "before": 150, "lost": None})
            pick("first")
            images({"chart": 110, "gone": 130, "before": 150, "lost": None})
            ok(f"{base}: an old revision has its own images, also with the same text, or if removed or renamed since")
            ok(f"{base}: an image whose blob is missing gets the placeholder")
            image("chart", 330)
            back.click()
            images({"chart": 330, "after": 150, "lost": 270})
            shot("latest" + ("" if base == "/" else "-d"))
            ok(f"{base}: Back to latest shows the images on disk, also one replaced meanwhile")
            page.goto(f"{LOCAL}{base}?rev={revs['latest'][:8]}")
            images({"chart": 210, "after": 150, "lost": 270})
            expect(strip).to_contain_text("This is the latest revision.")
            back.click()
            images({"chart": 330, "after": 150, "lost": 270})
            ok(f"{base}: a link to HEAD shows the images as committed")

        # ---- Local, a document that isn't the default one ----
        beta = next(d for d in api("workspace", PAIR) if d["path"] == "beta")
        page.goto(f"{PAIR}/d/{beta['local_id']}")
        images({"shared": 430})
        if not page.locator(".revision-item").count():
            history.click()
        pick("410 wide")
        images({"shared": 410})
        back.click()
        images({"shared": 430})
        ok("an image written as /assets/… is the revision's own, also if another document is the default one")

        # ---- Local, other addresses of images, at `/` ----
        other = os.path.join(HOME, "other")
        os.makedirs(os.path.join(other, "media"))
        verso("new", os.path.join(other, "other.md"))
        config = os.path.join(other, ".verso.other", "config.toml")
        with open(config) as f:
            text = re.sub(r"(?m)^assets_dirs?\s*=.*\n", "", f.read())
        assert "[document]\n" in text
        with open(config, "w") as f:
            f.write(text.replace("[document]\n", '[document]\nassets_dirs = ["media"]\n'))
        other_port = free_port()
        OTHER = f"http://127.0.0.1:{other_port}"
        with open(os.path.join(other, "other.md"), "w") as f:
            f.write(f"# Other\n\n![media](media/a.svg)\n\n![dot](media/./a.svg)\n\n![absolute]({OTHER}/media/a.svg)\n\n"
                    '```mermaid\nflowchart LR\n  A@{ img: "/media/a.svg", label: "x", w: 60, h: 60 }\n```\n')
        for width in [510, 530]:
            with open(os.path.join(other, "media", "a.svg"), "w") as f:
                f.write(svg(width))
            verso("commit", os.path.join(other, "other.md"), "-m", f"{width} wide")
        start(os.path.join(other, "other.md"), other_port)
        wide = {r["message"]: r["rev_id"] for r in api("revisions", OTHER)}
        page.goto(f"{OTHER}/?rev={wide['510 wide']}")
        images({"media": 510, "dot": 510, "absolute": 510})
        page.goto(f"{OTHER}/?rev={wide['530 wide']}")
        images({"media": 530, "dot": 530, "absolute": 530})
        expect(strip).to_contain_text("This is the latest revision.")
        expect(strip).to_contain_text("Images in diagrams may be newer than this revision.")
        ok("a revision's own images from another directory, with `.` in the path or an absolute address; diagrams in HEAD have a notice")

        # ---- Hosted ----
        with urllib.request.urlopen(urllib.request.Request(LOCAL, headers={"Accept": "text/html"})) as r:
            html = r.read().decode().replace(
                "<div id=\"app\"></div>", f"<script>window.__VERSO_API__='{HOSTED_DOC}'</script><div id=\"app\"></div>")
        knows_rev, asked = True, []

        def answer(route):
            path, _, query = route.request.url.removeprefix(HOSTED).partition("?")
            if path == HOSTED_DOC:
                return route.fulfill(body=html, content_type="text/html")
            if path.endswith(("/api/workspace", "/sync-status")):
                return route.fulfill(status=404, json={})
            if path.startswith(f"{HOSTED_DOC}/assets/"):
                asked.append(query)
                # It has no working copy: without `rev`, or not knowing it, it sends HEAD's.
                query = query if knows_rev and query else f"rev={revs['latest']}"
            url = LOCAL + path.removeprefix(HOSTED_DOC) + (f"?{query}" if query else "")
            response = route.fetch(url=url, headers={"accept": "*/*"})
            if not knows_rev and "/api/revisions/" in path:
                return route.fulfill(json={k: v for k, v in response.json().items() if k != "assets_by_rev"})
            return route.fulfill(response=response)

        context.route(f"{HOSTED}/**", answer)
        context.route_web_socket(re.compile(r"verso\.test"), lambda ws: None)
        page.goto(f"{HOSTED}{HOSTED_DOC}?rev={revs['first']}")
        images({"chart": 110, "gone": 130, "before": 150, "lost": None})
        expect(strip).not_to_contain_text("Images")
        ok("hosted, with rev for assets: an old revision has its own images, and no notice")
        knows_rev = False
        asked.clear()
        page.goto("about:blank")
        page.goto(f"{HOSTED}{HOSTED_DOC}?rev={revs['first']}")
        images({"chart": 210, "gone": None, "before": None, "lost": 270}, "image not found")
        expect(strip).to_contain_text(NOTICE)
        assert asked and not any(asked), asked
        shot("hosted-without-rev")
        ok("hosted, without: the current images, with the notice")
        browser.close()
finally:
    for server in servers:
        server.terminate()
        server.wait()
    shutil.rmtree(HOME, ignore_errors=True)
print("all checks passed")
