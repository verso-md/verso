//! End-to-end tests of `verso open` and `verso daemon`, against real daemon
//! processes. Each test has its own `VERSO_HOME` and an OS-assigned port, so
//! they never touch the user's daemon on 3773.

use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use verso_core::identity::contributor_for;
use verso_core::objects::compute_contributor_id;
use verso_core::store::Store;

const VERSO: &str = env!("CARGO_BIN_EXE_verso");

struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        Env {
            tmp: tempfile::tempdir().unwrap(),
        }
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    fn command(&self, exe: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .current_dir(self.tmp.path())
            // `verso pull <url>` downloads to `~/verso`.
            .env("HOME", self.tmp.path())
            .env("VERSO_HOME", self.home())
            .env("VERSO_DAEMON_PORT", "0")
            .env("VERSO_AUTHOR_NAME", "Test")
            .env_remove("VERSO_AGENT")
            .env("VERSO_AUTHOR_EMAIL", "test@example.com");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(Path::new(VERSO), args).output().unwrap()
    }

    /// Run a command that must succeed, and return its stdout.
    fn ok(&self, args: &[&str]) -> String {
        stdout_of(args, self.run(args))
    }

    /// Run a command that must fail, and return its stderr.
    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert_eq!(out.status.code(), Some(1), "verso {args:?}: {out:?}");
        String::from_utf8(out.stderr).unwrap()
    }

    /// Create a document in a directory of its own.
    fn doc(&self, dir: &str, stem: &str) -> String {
        let dir = self.tmp.path().join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{stem}.md"));
        let file = file.to_str().unwrap().to_string();
        self.ok(&["new", &file]);
        std::fs::write(&file, format!("# Title of {stem}\n")).unwrap();
        file
    }

    fn info(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.home().join("daemon.json")).unwrap()).unwrap()
    }

    fn port(&self) -> u16 {
        self.info()["port"].as_u64().unwrap() as u16
    }

    /// The `Authorization` header with the daemon's token.
    fn bearer(&self) -> String {
        let token = std::fs::read_to_string(self.home().join("daemon.token")).unwrap();
        format!("Authorization: Bearer {token}\r\n")
    }

    /// Start `verso serve` on `port` with its output in `serve.log`, and wait
    /// until it answers.
    fn serve(&self, port: u16, args: &[&str]) -> Killed {
        let log = std::fs::File::create(self.serve_log()).unwrap();
        let port_arg = port.to_string();
        let mut cmd = self.command(Path::new(VERSO), &["serve"]);
        cmd.args(args)
            .args(["--no-open", "--strict-port", "--port", &port_arg])
            .stdout(Stdio::null())
            .stderr(log);
        let server = Killed(cmd.spawn().unwrap());
        wait_for("verso serve", || {
            TcpStream::connect(("127.0.0.1", port)).is_ok()
        });
        server
    }

    fn serve_log(&self) -> PathBuf {
        self.tmp.path().join("serve.log")
    }

    /// The index's rows: each document's path, `local_id` and `doc_id`.
    fn index(&self) -> Vec<(String, String, Option<String>)> {
        let conn = rusqlite::Connection::open(self.home().join("state.db")).unwrap();
        let sql = "SELECT path, local_id, doc_id FROM documents ORDER BY path";
        let mut query = conn.prepare(sql).unwrap();
        let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)));
        rows.unwrap().map(Result::unwrap).collect()
    }

    /// Delete the index, which no daemon may have open. Returns whether there was one.
    fn delete_index(&self) -> bool {
        for file in ["state.db-wal", "state.db-shm"] {
            let _ = std::fs::remove_file(self.home().join(file));
        }
        std::fs::remove_file(self.home().join("state.db")).is_ok()
    }

    /// Run all of `commands` at once. They must succeed, without warnings.
    fn ok_at_once(&self, commands: &[Vec<&str>]) {
        let running: Vec<_> = commands
            .iter()
            .map(|args| {
                let mut cmd = self.command(Path::new(VERSO), args);
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
                (args, cmd.spawn().unwrap())
            })
            .collect();
        for (args, child) in running {
            let out = child.wait_with_output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "verso {args:?}: {stderr}");
            assert!(!stderr.contains("warning"), "verso {args:?}: {stderr}");
        }
    }

    fn pid(&self) -> u64 {
        self.info()["pid"].as_u64().unwrap()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
    }
}

fn stdout_of(args: &[&str], out: Output) -> String {
    assert!(out.status.success(), "verso {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// Send an HTTP request and return the status and body.
fn http(port: u16, method: &str, path: &str, headers: &str) -> (u16, String) {
    let (status, _, body) = http_full(port, method, path, headers);
    (status, body)
}

/// The `Host` header for `port`, unless `headers` has another.
fn host_header(port: u16, headers: &str) -> String {
    match headers.contains("Host: ") {
        true => String::new(),
        false => format!("Host: 127.0.0.1:{port}\r\n"),
    }
}

/// [`http`], also returning the response's status line and headers.
fn http_full(port: u16, method: &str, path: &str, headers: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.0\r\n{}{headers}\r\n",
        host_header(port, headers)
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, head.to_string(), body.to_string())
}

fn get_json(port: u16, path: &str, headers: &str) -> Value {
    let (status, body) = http(port, "GET", path, headers);
    assert_eq!(status, 200, "{path}: {body}");
    serde_json::from_str(&body).unwrap()
}

/// `http://127.0.0.1:<port>/<path>` → (`<port>`, `/<path>`)
fn split_link(url: &str) -> (u16, String) {
    let rest = url.trim().strip_prefix("http://127.0.0.1:").unwrap();
    let (port, path) = rest.split_once('/').unwrap();
    (port.parse().unwrap(), format!("/{path}"))
}

/// The port and page of the link `verso open --no-open` prints:
/// `http://127.0.0.1:<port>/auth?nonce=<nonce>&next=/d/<id>`
/// → (`<port>`, `/d/<id>`)
fn split_url(url: &str) -> (u16, String) {
    let (port, path) = split_link(url);
    assert!(path.starts_with("/auth?nonce="), "{url}");
    let (_, page) = path.split_once("&next=").unwrap();
    (port, page.to_string())
}

/// Follow a sign-in link as a browser would. Returns the `Cookie` header of
/// the session it starts.
fn sign_in(port: u16, link: &str) -> String {
    let (status, head, _) = http_full(port, "GET", link, "Accept: text/html\r\n");
    assert_eq!(status, 302, "{head}");
    let cookie = head
        .lines()
        .find_map(|l| l.strip_prefix("set-cookie: "))
        .unwrap_or_else(|| panic!("no cookie in {head}"));
    assert!(cookie.starts_with(&format!("verso_session_{port}=")));
    assert!(cookie.contains("; HttpOnly; SameSite=Strict"), "{cookie}");
    format!("Cookie: {}\r\n", cookie.split(';').next().unwrap())
}

/// A process that is killed when the test ends, however it ends.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A port that was free a moment ago, for tests that need to know it.
fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// How long to wait for something that must happen. Only a failure waits this
/// long, so it allows for a heavily loaded machine.
const ARRIVES: Duration = Duration::from_secs(60);

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + ARRIVES;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Delete `dir`, again if a running daemon creates a file in it meanwhile, such
/// as a lock.
fn remove_dir_all(dir: &Path) {
    wait_for(
        "the directory to be deleted",
        || match std::fs::remove_dir_all(dir) {
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => false,
            result => {
                result.unwrap();
                true
            }
        },
    );
}

#[test]
fn open_reuses_one_daemon_across_directories() {
    let env = Env::new();
    let (a, b) = (env.doc("one", "alpha"), env.doc("two/deep", "beta"));

    let (port, page_a) = split_url(&env.ok(&["open", "--no-open", &a]));
    let pid = env.pid();
    let (port_b, page_b) = split_url(&env.ok(&["open", "--no-open", &b]));
    assert_eq!((port, pid), (port_b, env.pid()), "one shared daemon");
    assert_ne!(page_a, page_b);
    let auth = env.bearer();

    for (page, title) in [(&page_a, "Title of alpha"), (&page_b, "Title of beta")] {
        assert_eq!(
            get_json(port, &format!("{page}/api/doc"), &auth)["title"],
            title
        );
    }
    assert_eq!(
        get_json(port, "/health", ""),
        serde_json::json!({"status": "ok", "kind": "daemon"})
    );
    assert_eq!(
        get_json(port, "/api/workspace", &auth)
            .as_array()
            .unwrap()
            .len(),
        2
    );
    // There is no default document.
    assert_eq!(http(port, "GET", "/api/doc", &auth).0, 404);

    // Documents other commands record show up without a restart, and deleted
    // ones drop out.
    let gamma = env.doc("three", "gamma");
    env.ok(&["commit", "-m", "write", &gamma]);
    std::fs::remove_file(&a).unwrap();
    let listed = get_json(port, "/api/workspace", &auth);
    let titles: Vec<_> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Title of gamma", "Title of beta"]);

    // IDs outlive the daemon.
    env.ok(&["daemon", "stop"]);
    let (_, again) = split_url(&env.ok(&["open", "--no-open", &b]));
    assert_eq!(again, page_b);
}

/// A document opened through a symlinked directory stays that document when
/// the link is pointed somewhere else.
#[cfg(unix)]
#[test]
fn open_through_a_symlink_keeps_the_document() {
    let env = Env::new();
    env.doc("real", "doc");
    let other = env.doc("other", "doc");
    std::fs::write(&other, "# Someone else\n").unwrap();
    let link = env.tmp.path().join("link");
    std::os::unix::fs::symlink(env.tmp.path().join("real"), &link).unwrap();

    let through_link = link.join("doc.md");
    let (port, page) = split_url(&env.ok(&["open", "--no-open", through_link.to_str().unwrap()]));
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(env.tmp.path().join("other"), &link).unwrap();
    assert_eq!(
        get_json(port, &format!("{page}/api/doc"), &env.bearer())["title"],
        "Title of doc"
    );
}

/// `../` links reach assets directories with no document next to them, if a
/// registered document contains the link and its `assets_dirs` allow it.
#[test]
fn daemon_serves_linked_assets_outside_the_document_directory() {
    let env = Env::new();
    // As the daemon does: `/var` is a symlink on macOS.
    let tmp = env.tmp.path().canonicalize().unwrap();
    let write = |path: &str| {
        let file = tmp.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, path).unwrap();
    };
    let served = [
        "delta/assets/red.png",
        "delta/shared/assets/my pic.png",
        "delta/media/m.png",
        // Folders above the project may have any name.
        ".work/target/p/assets/w.png",
    ];
    // Linked too, but not in an allowed folder.
    let mut refused = vec![
        "delta/secret.txt",
        "delta/other/media/m.png",
        // Only `sibling.md` lists `figs`, and it doesn't link to the file.
        "delta/figs/f.png",
        "delta/assets/.private/key.png",
        "delta/.hidden/assets/h.png",
        "delta/node_modules/assets/n.png",
        "delta/target/assets/t.png",
        // `gamma` holds a document, which goes by its own `assets_dirs`.
        "gamma/media/g.png",
        // The smallest folder with both the document and the file is `$HOME`.
        "assets/home.png",
    ];
    for path in served.iter().chain(&refused) {
        write(path);
    }
    write("delta/assets/unlinked.png");
    write("outside/real.png");
    #[cfg(unix)]
    for (target, link) in [
        ("outside/real.png", "delta/assets/link.png"),
        ("delta/secret.txt", "delta/assets/secret.png"),
        ("outside", "delta/linked/assets"),
        ("delta/.hidden", "delta/visible"),
        ("delta/assets/.private", "delta/assets/pub"),
    ] {
        let link = tmp.join(link);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(tmp.join(target), link).unwrap();
    }
    refused.extend([
        "delta/assets/link.png",
        "delta/assets/secret.png",
        "delta/linked/assets/real.png",
        "delta/visible/assets/h.png",
        "delta/assets/pub/key.png",
        "delta/sub/.verso.lone/HEAD",
        "delta/assets",
        "delta/assets/missing.png",
    ]);

    let doc = env.doc("delta/sub", "lone");
    let work_doc = env.doc(".work/target/p/sub", "work");
    std::fs::write(&work_doc, "![](../assets/w.png)\n").unwrap();
    let neighbor = env.doc("gamma", "neighbor");
    let sibling = env.doc("delta/sibling", "sibling");
    for (store, dirs) in [
        ("delta/sub/.verso.lone", r#"["assets", "media"]"#),
        ("delta/sibling/.verso.sibling", r#"["figs"]"#),
    ] {
        let config = tmp.join(store).join("config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        let listed = format!("[document]\nassets_dirs = {dirs}");
        let changed = text.replace("[document]", &listed);
        assert!(changed.contains(&listed), "{text}");
        std::fs::write(&config, changed).unwrap();
    }
    let links: String = served
        .iter()
        .chain(&refused)
        .map(|path| format!("![](<../../{path}>)\n\n"))
        .collect();
    std::fs::write(&doc, &links).unwrap();

    let open = |file: &str| {
        let args = ["open", "--no-open", file];
        let mut cmd = env.command(Path::new(VERSO), &args);
        split_url(&stdout_of(&args, cmd.env("HOME", &tmp).output().unwrap()))
    };
    let (port, page) = open(&doc);
    open(&work_doc);
    open(&neighbor);
    open(&sibling);
    let auth = env.bearer();
    // The URL the page requests: the file's path from the filesystem root.
    // Its segments are encoded: on Windows they include `?` and `C:`.
    let root = tmp.to_str().unwrap().replace('\\', "/");
    let root: Vec<String> = root
        .trim_start_matches('/')
        .split('/')
        .map(|s| utf8_percent_encode(s, NON_ALPHANUMERIC).to_string())
        .collect();
    let root = root.join("/");
    let get = |path: &str| {
        let url = format!("/d/{root}/{}", path.replace(' ', "%20"));
        http_full(port, "GET", &url, &auth)
    };

    for path in served {
        let (status, head, body) = get(path);
        assert_eq!((status, body.as_str()), (200, path), "{head}");
        assert!(head.contains("content-type: image/png"), "{head}");
    }
    refused.extend([
        "delta/assets/unlinked.png",
        "delta/assets/../secret.txt",
        "delta/assets/..%2Fsecret.txt",
        "delta/assets/%2e%2e/secret.txt",
        "delta/sub/../assets/red.png",
        "delta/sub/%2e%2e/assets/red.png",
    ]);
    for path in refused {
        assert_eq!(get(path).0, 404, "{path}");
    }
    assert_eq!(
        http(port, "GET", &format!("{page}/../assets/red.png"), &auth).0,
        404
    );

    // `figs` was refused above for want of a link from the document listing it.
    std::fs::write(&sibling, "![](../figs/f.png)\n").unwrap();
    assert_eq!(get("delta/figs/f.png").0, 200);

    // A link may spell a folder in another case where the filesystem allows
    // it: the shared folder is still `delta`, not `$HOME` above it.
    std::fs::write(&doc, format!("{links}![](../../DELTA/assets/red.png)\n")).unwrap();
    let expected = match tmp.join("DELTA").exists() {
        true => 200,
        false => 404,
    };
    assert_eq!(get("DELTA/assets/red.png").0, expected);

    // A file stops being served along with the link to it.
    std::fs::write(&doc, "# No images\n").unwrap();
    assert_eq!(get("delta/assets/red.png").0, 404);
}

#[test]
fn open_accepts_a_directory_or_nothing() {
    let env = Env::new();
    let (port, page) = split_url(&env.ok(&["open", "--no-open"]));
    assert_eq!(page, "/");
    let (status, body) = http(
        port,
        "GET",
        "/",
        &format!("Accept: text/html\r\n{}", env.bearer()),
    );
    assert_eq!(status, 200);
    assert!(body.contains("verso open"), "no documents yet: {body}");

    env.doc("docs", "a");
    let dir = env.tmp.path().join("docs");
    let dir = dir.to_str().unwrap();
    assert!(split_url(&env.ok(&["open", "--no-open", dir]))
        .1
        .starts_with("/d/"));
    env.doc("docs", "b");
    assert_eq!(split_url(&env.ok(&["open", "--no-open", dir])).1, "/home");

    // A store whose working copy is gone has nothing to open.
    let stale = env.doc("stale", "gone");
    std::fs::remove_file(&stale).unwrap();
    let err = env.fails(&["open", "--no-open", &stale]);
    assert!(err.contains("file not found"), "{err}");
    let stale_dir = env.tmp.path().join("stale");
    let err = env.fails(&["open", "--no-open", stale_dir.to_str().unwrap()]);
    assert!(err.contains("no verso document found"), "{err}");

    let empty = env.tmp.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let err = env.fails(&["open", "--no-open", empty.to_str().unwrap()]);
    assert!(err.contains("no verso document found"), "{err}");
}

#[test]
fn concurrent_opens_share_a_daemon() {
    let env = Env::new();
    // A fixed port, as on 3773: late starters find it taken by the winner.
    let port = free_port();
    let docs: Vec<String> = (0..4).map(|i| env.doc(&format!("d{i}"), "doc")).collect();
    let children: Vec<Child> = docs
        .iter()
        .map(|doc| {
            env.command(Path::new(VERSO), &["open", "--no-open", doc])
                .env("VERSO_DAEMON_PORT", port.to_string())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let ports: Vec<u16> = children
        .into_iter()
        .map(|c| split_url(&stdout_of(&["open"], c.wait_with_output().unwrap())).0)
        .collect();
    assert_eq!(ports, [port; 4]);

    // The starts that lost the race don't take over once the winner stops.
    env.ok(&["daemon", "stop"]);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(env.fails(&["daemon", "status"]).contains("not running"));
}

#[test]
fn daemon_lifecycle() {
    let env = Env::new();
    let not_running = "not running";
    assert!(env.fails(&["daemon", "status"]).contains(not_running));
    assert!(env.fails(&["daemon", "token"]).contains(not_running));
    assert!(env.ok(&["daemon", "stop"]).contains(not_running));

    env.ok(&["daemon", "start"]);
    let first_pid = env.pid();
    let err = env.fails(&["daemon", "start"]);
    assert!(err.contains("already running"), "{err}");

    let doc = env.doc("docs", "listed");
    env.ok(&["commit", "-m", "write", &doc]);
    let status = env.ok(&["daemon", "status"]);
    for expected in [
        format!("pid:          {first_pid}"),
        format!("port:         {}", env.port()),
        format!("version:      {}", env!("CARGO_PKG_VERSION")),
        "uptime:".to_string(),
        "active syncs: 0".to_string(),
        "documents:    1".to_string(),
        "listed.md".to_string(),
    ] {
        assert!(status.contains(&expected), "{expected:?} in {status}");
    }
    // The control routes need the token.
    let token = env.ok(&["daemon", "token"]).trim().to_string();
    for headers in ["", "Authorization: Bearer wrong\r\n"] {
        assert_eq!(http(env.port(), "POST", "/daemon/shutdown", headers).0, 401);
        assert_eq!(http(env.port(), "GET", "/daemon/status", headers).0, 401);
    }
    let auth = format!("Authorization: Bearer {token}\r\n");
    // A shutdown meant for a daemon that has since been replaced.
    let stale = "/daemon/shutdown?pid=1";
    assert_eq!(http(env.port(), "POST", stale, &auth).0, 409);
    assert_eq!(http(env.port(), "GET", "/daemon/status", &auth).0, 200);

    // Stopping and starting keeps the token; restarting replaces it.
    env.ok(&["daemon", "stop"]);
    assert!(!env.home().join("daemon.json").exists());
    env.ok(&["daemon", "start"]);
    assert_eq!(env.ok(&["daemon", "token"]).trim(), token);
    let pid = env.pid();
    env.ok(&["daemon", "restart"]);
    assert_ne!(env.pid(), pid);
    assert_ne!(env.ok(&["daemon", "token"]).trim(), token);
}

/// A copy of verso in the test's directory: another build, by its path and
/// modification time.
fn copy_of_verso(env: &Env) -> PathBuf {
    let exe = env
        .tmp
        .path()
        .join(format!("verso{}", std::env::consts::EXE_SUFFIX));
    rebuild(&exe, 1_000_000_000);
    exe
}

/// Make `exe` look rebuilt in place. Replaced, as an install does: macOS
/// kills a program whose file was opened for writing after it started.
fn rebuild(exe: &Path, mtime: u64) {
    let new = exe.with_extension("new");
    std::fs::copy(VERSO, &new).unwrap();
    std::fs::File::options()
        .append(true)
        .open(&new)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(mtime))
        .unwrap();
    std::fs::rename(&new, exe).unwrap();
}

#[test]
fn open_restarts_a_daemon_rebuilt_in_place() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    let exe = copy_of_verso(&env);
    let run = |args: &[&str]| env.command(&exe, args).output().unwrap();
    stdout_of(&["daemon", "start"], run(&["daemon", "start"]));
    let (old_pid, token) = (env.pid(), env.ok(&["daemon", "token"]));
    rebuild(&exe, 1_100_000_000);

    let status = run(&["daemon", "status"]);
    let err = String::from_utf8_lossy(&status.stderr);
    assert!(err.contains("older build"), "{err}");
    assert_eq!(env.pid(), old_pid, "status only reports it");

    // A setting the new daemon can't start with must not cost the old one.
    let args = ["open", "--no-open", &doc];
    let out = env
        .command(&exe, &args)
        .env("VERSO_DAEMON_PORT", "nonsense")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(env.pid(), old_pid);

    // With no port set, the restart stays on the port open tabs are using.
    let port = env.port();
    let out = env
        .command(&exe, &args)
        .env_remove("VERSO_DAEMON_PORT")
        .output()
        .unwrap();
    assert_eq!(split_url(&stdout_of(&args, out)).0, port);
    assert_ne!(env.pid(), old_pid);
    assert_eq!(
        stdout_of(&["daemon", "token"], run(&["daemon", "token"])),
        token,
        "open tabs keep working"
    );
    let pid = env.pid();
    stdout_of(&args, run(&args));
    assert_eq!(env.pid(), pid, "the same build is reused");
}

#[test]
fn open_keeps_a_daemon_from_another_copy_of_verso() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    let exe = copy_of_verso(&env);
    let args = ["daemon", "start"];
    stdout_of(&args, env.command(&exe, &args).output().unwrap());
    let pid = env.pid();

    // As with an installed verso and a worktree's build: neither replaces
    // the other's daemon.
    let out = env.run(&["open", "--no-open", &doc]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("different build"));
    assert_eq!(env.pid(), pid);
    let status = env.run(&["daemon", "status"]);
    assert!(String::from_utf8_lossy(&status.stderr).contains("verso daemon restart"));
}

#[test]
fn open_reports_a_serve_holding_the_port() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    let port = free_port();
    let port_arg = port.to_string();
    let _serve = env.serve(port, &[&doc]);
    assert_eq!(
        get_json(port, "/health", ""),
        serde_json::json!({"status": "ok", "kind": "serve"})
    );

    for args in [
        &["open", "--no-open", &doc][..],
        &["daemon", "start"],
        &["daemon", "run"],
    ] {
        let out = env
            .command(Path::new(VERSO), args)
            .env("VERSO_DAEMON_PORT", &port_arg)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains("`verso serve` is running on port"), "{err}");
        assert!(err.contains("verso serve --port"), "{err}");
    }

    // Moving a running daemon onto the taken port fails before it is stopped.
    env.ok(&["daemon", "start"]);
    let pid = env.pid();
    let out = env
        .command(Path::new(VERSO), &["daemon", "restart"])
        .env("VERSO_DAEMON_PORT", &port_arg)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("`verso serve` is running on port"));
    assert_eq!(env.pid(), pid);
    env.ok(&["daemon", "status"]);
}

#[test]
fn run_on_another_port_needs_verso_home() {
    let env = Env::new();
    let out = env
        .command(
            Path::new(VERSO),
            &["daemon", "run", "--foreground", "--port", "0"],
        )
        .env_remove("VERSO_HOME")
        .env("HOME", env.home())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("set VERSO_HOME"), "{err}");
    assert!(!env.home().exists(), "nothing was created");
}

#[test]
fn foreground_daemon_serves_open_and_stops() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    let mut daemon = Killed(
        env.command(Path::new(VERSO), &["daemon", "run", "--foreground"])
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for("daemon.json", || env.home().join("daemon.json").exists());
    env.ok(&["open", "--no-open", &doc]);
    assert_eq!(env.pid(), u64::from(daemon.0.id()));

    env.ok(&["daemon", "stop"]);
    assert!(daemon.0.wait().unwrap().success());
}

#[cfg(unix)]
fn signal(pid: u64, name: &str) {
    let status = Command::new("kill")
        .args([name, &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

#[cfg(unix)]
#[test]
fn daemon_survives_hangup_and_recovers_from_a_crash() {
    let env = Env::new();
    env.ok(&["daemon", "start"]);
    let pid = env.pid();
    signal(pid, "-HUP");
    env.ok(&["daemon", "status"]);

    signal(pid, "-KILL");
    wait_for("the daemon to die", || {
        !env.run(&["daemon", "status"]).status.success()
    });
    // `daemon.json` still names the dead process.
    assert_eq!(env.pid(), pid);
    env.ok(&["open", "--no-open"]);
    assert_ne!(env.pid(), pid);
}

/// A daemon that can't answer is terminated through the OS.
#[cfg(unix)]
#[test]
fn stop_kills_a_hung_daemon() {
    let env = Env::new();
    // Installed under a long path, and with COLUMNS exported: `ps` must not
    // cut off the command line `stop` recognizes the daemon by.
    let dir = env.tmp.path().join("long-directory-name".repeat(8));
    std::fs::create_dir(&dir).unwrap();
    let exe = dir.join("verso");
    std::fs::copy(VERSO, &exe).unwrap();
    let command = |args: &[&str]| {
        let mut cmd = env.command(&exe, args);
        cmd.env("COLUMNS", "80");
        cmd
    };
    let start = ["daemon", "start"];
    stdout_of(&start, command(&start).output().unwrap());
    signal(env.pid(), "-STOP");
    // `stop` waits for an answer, then for SIGTERM to work, before SIGKILL.
    let stop = ["daemon", "stop"];
    let mut cmd = command(&stop);
    cmd.env("VERSO_TEST_DAEMON_WAIT_MS", "1000");
    let out = stdout_of(&stop, cmd.output().unwrap());
    assert!(out.contains("stopped"), "{out}");
    assert!(env.fails(&["daemon", "status"]).contains("not running"));
}

/// Open a WebSocket and return the status of the handshake.
fn websocket(port: u16, path: &str, headers: &str) -> u16 {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\n{}Connection: Upgrade\r\n\
         Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{headers}\r\n",
        host_header(port, headers)
    )
    .unwrap();
    let mut head = [0; 12];
    stream.read_exact(&mut head).unwrap();
    std::str::from_utf8(&head[9..]).unwrap().parse().unwrap()
}

#[test]
fn daemon_requests_need_a_session_or_the_token() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    let (port, link) = split_link(&env.ok(&["open", "--no-open", &doc]));
    let (_, page) = link.split_once("&next=").unwrap();
    let (api, ws) = (format!("{page}/api/doc"), format!("{page}/api/ws"));

    for path in [
        "/",
        "/home",
        "/assets/x.png",
        "/api/workspace",
        page,
        &api,
        "/nope",
    ] {
        assert_eq!(http(port, "GET", path, "").0, 401, "{path}");
    }
    assert_eq!(http(port, "POST", &api, "").0, 401);
    assert_eq!(http(port, "POST", "/daemon/nonce", "").0, 401);
    assert_eq!(websocket(port, &ws, ""), 401);
    let (_, html) = http(port, "GET", page, "Accept: text/html\r\n");
    assert!(html.contains("verso open"), "{html}");

    let cookie = sign_in(port, &link);
    assert_eq!(http(port, "GET", &link, "").0, 401, "the link works once");
    assert_eq!(get_json(port, &api, &cookie)["title"], "Title of doc");
    let own = format!("Origin: http://127.0.0.1:{port}\r\n");
    let foreign = "Origin: http://127.0.0.1:1\r\n";
    assert_eq!(websocket(port, &ws, &format!("{cookie}{own}")), 101);
    assert_eq!(websocket(port, &ws, &format!("{cookie}{foreign}")), 403);
    assert_eq!(websocket(port, &ws, &cookie), 403);
    assert_eq!(websocket(port, &ws, &env.bearer()), 101);
    // Another local server sees the cookie, so it can't control the daemon.
    assert_eq!(http(port, "POST", "/daemon/shutdown", &cookie).0, 401);

    // Sessions last until the token is replaced.
    let restarted = |args: &[&str]| {
        let mut cmd = env.command(Path::new(VERSO), args);
        let out = cmd.env("VERSO_DAEMON_PORT", port.to_string()).output();
        stdout_of(args, out.unwrap());
    };
    env.ok(&["daemon", "stop"]);
    restarted(&["daemon", "start"]);
    assert_eq!(http(port, "GET", &api, &cookie).0, 200);
    restarted(&["daemon", "restart"]);
    assert_eq!(http(port, "GET", &api, &cookie).0, 401);
}

#[test]
fn no_auth_is_for_foreground_daemons() {
    let env = Env::new();
    let args = ["daemon", "run", "--detached", "--no-auth"];
    assert_eq!(env.run(&args).status.code(), Some(2));

    let doc = env.doc("docs", "doc");
    let _daemon = Killed(
        env.command(
            Path::new(VERSO),
            &[
                "daemon",
                "run",
                "--no-auth",
                "--allow-origin",
                "http://localhost:5174",
            ],
        )
        .stderr(Stdio::null())
        .spawn()
        .unwrap(),
    );
    wait_for("daemon.json", || env.home().join("daemon.json").exists());
    let (port, page) = split_url(&env.ok(&["open", "--no-open", &doc]));
    let api = format!("{page}/api/doc");
    assert_eq!(http(port, "GET", &api, "").0, 200);
    assert_eq!(
        http(port, "GET", &api, "Origin: http://localhost:5174\r\n").0,
        200
    );
    assert_eq!(
        http(port, "GET", &api, "Origin: http://localhost:5175\r\n").0,
        403
    );
    assert_eq!(http(port, "POST", "/daemon/shutdown", "").0, 401);
    let mutation = "mutation { registerDocument(path: \"/x.md\") { id } }";
    let (_, refused) = post_graphql(port, "", mutation);
    assert!(refused.contains("needs the token"), "{refused}");
}

#[test]
fn serve_needs_no_auth_and_leaves_the_index_alone() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    env.doc("docs", "other");
    env.delete_index();

    let dir = Path::new(&doc).parent().unwrap().to_str().unwrap();
    for args in [&[&*doc][..], &[dir], &["--workspace", dir]] {
        let port = free_port();
        let _serve = env.serve(port, args);
        let title = &get_json(port, "/api/doc", "")["title"];
        assert_eq!(title, "Title of doc", "{args:?}");
        let id = get_json(port, "/api/doc", "")["local_id"].clone();
        let page = format!("/d/{}/api", id.as_str().unwrap());
        let json = "Content-Type: application/json\r\nContent-Length: 15\r\n";
        let comment = format!("{json}\r\n{{\"body\":\"hi\"}}");
        let comments = format!("{page}/comments");
        // The length counts the line break `http` adds: closing a connection
        // with unread bytes could reset it before the response is read.
        assert_eq!(http(port, "POST", &comments, &comment).0, 201, "{args:?}");
        assert_eq!(websocket(port, &format!("{page}/ws"), ""), 101);

        let foreign = "Origin: https://evil.example\r\n";
        assert_eq!(http(port, "GET", "/api/doc", foreign).0, 403);
        assert_eq!(websocket(port, &format!("{page}/ws"), foreign), 403);
        let cross_site = "Sec-Fetch-Site: cross-site\r\n";
        assert_eq!(http(port, "POST", &comments, cross_site).0, 403);
        let (_, head, _) = http_full(port, "GET", "/api/doc", "");
        assert!(!head.contains("access-control-allow-origin"), "{head}");

        let query = format!("{{ document(id: {id}) {{ title comments {{ body }} }} }}");
        let document = graphql(port, "", &query)["document"].take();
        assert_eq!(document["title"], "Title of doc", "{args:?}");
        // One was added in each round.
        assert_eq!(document["comments"][0]["body"], "hi", "{args:?}");
        // Without a body, as in `graphql_requests_need_credentials_and_this_origin`.
        for refused in [foreign, cross_site, "Host: evil.example\r\n"] {
            assert_eq!(http(port, "POST", "/graphql", refused).0, 403, "{refused}");
        }
        // What a page of another site can send without asking first isn't JSON.
        let plain = "Content-Type: text/plain\r\nContent-Length: 2\r\n";
        assert_eq!(http(port, "POST", "/graphql", plain).0, 415);
        // Queries aren't run by following a link.
        let link = "/graphql?query=%7Bcapabilities%7Bsync%7D%7D";
        assert_eq!(http(port, "GET", link, "").0, 405);
    }
    assert!(!env.delete_index());
}

#[test]
fn serve_auth_prints_a_link_and_a_token() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    let port = free_port();
    let _serve = env.serve(port, &[&doc, "--auth"]);
    let mut log = String::new();
    wait_for("the token", || {
        log = std::fs::read_to_string(env.serve_log()).unwrap();
        log.contains("Bearer ") && log.ends_with('\n')
    });

    assert_eq!(http(port, "GET", "/api/doc", "").0, 401);
    assert_eq!(http(port, "POST", "/graphql", "").0, 401);
    assert_eq!(http(port, "GET", "/health", "").0, 200);
    let (_, token) = log.split_once("Bearer ").unwrap();
    let bearer = format!("Authorization: Bearer {}\r\n", &token[..64]);
    assert_eq!(http(port, "GET", "/api/doc", &bearer).0, 200);
    let (_, link) = log.split_once(&format!("localhost:{port}")).unwrap();
    let cookie = sign_in(port, link.lines().next().unwrap());
    assert_eq!(http(port, "GET", "/api/doc", &cookie).0, 200);
    for auth in [&bearer, &cookie] {
        let document = graphql(port, auth, "{ defaultDocument { title } }");
        assert_eq!(document["defaultDocument"]["title"], "Title of doc");
    }
}

/// Send a GraphQL request, and return the status and body.
fn post_graphql(port: u16, headers: &str, query: &str) -> (u16, String) {
    let body = serde_json::json!({ "query": query }).to_string();
    // The line break `http` adds after the headers is part of the body.
    let headers = format!(
        "{headers}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len() + 2
    );
    http(port, "POST", "/graphql", &headers)
}

/// Run a GraphQL request that must succeed, and return its `data`.
fn graphql(port: u16, auth: &str, query: &str) -> Value {
    let (status, body) = post_graphql(port, auth, query);
    assert_eq!(status, 200, "{body}");
    let mut body: Value = serde_json::from_str(&body).unwrap();
    assert!(body.get("errors").is_none(), "{body}");
    body["data"].take()
}

/// A GraphQL subscription over a WebSocket.
struct Events(tungstenite::WebSocket<TcpStream>);

impl Events {
    /// Subscribe to `field`, and wait until the subscription is running.
    fn subscribe(port: u16, auth: &str, field: &str, query: &str) -> Self {
        let mut events = Self::subscribe_raw(port, auth, query);
        let first = events.next();
        assert_eq!(
            first["payload"]["data"][field]["type"], "SUBSCRIBED",
            "{first}"
        );
        events
    }

    fn subscribe_raw(port: u16, auth: &str, query: &str) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(ARRIVES)).unwrap();
        let token = auth.trim().strip_prefix("Authorization: ").unwrap();
        let request = tungstenite::http::Request::builder()
            .uri(format!("ws://127.0.0.1:{port}/graphql"))
            .header("Host", format!("127.0.0.1:{port}"))
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("Sec-WebSocket-Protocol", "graphql-transport-ws")
            .header("Authorization", token)
            .body(())
            .unwrap();
        let (socket, _) = tungstenite::client(request, stream).unwrap();
        let mut events = Events(socket);
        events.send(serde_json::json!({"type": "connection_init"}));
        assert_eq!(events.next()["type"], "connection_ack");
        events.send(serde_json::json!({
            "id": "1", "type": "subscribe", "payload": {"query": query}
        }));
        events
    }

    fn send(&mut self, message: Value) {
        self.0.send(message.to_string().into()).unwrap();
    }

    fn next(&mut self) -> Value {
        let message = self.0.read().expect("a message in time");
        serde_json::from_str(message.to_text().unwrap()).unwrap()
    }

    /// Wait for an event of subscription `field` that `matches`.
    fn wait_for(&mut self, field: &str, matches: impl Fn(&Value) -> bool) -> Value {
        loop {
            let mut message = self.next();
            let event = message["payload"]["data"][field].take();
            if !event.is_null() && matches(&event) {
                return event;
            }
        }
    }
}

#[test]
fn graphql_requests_need_credentials_and_this_origin() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    let (port, link) = split_link(&env.ok(&["open", "--no-open", &doc]));
    let (cookie, bearer) = (sign_in(port, &link), env.bearer());
    let own = format!("Origin: http://127.0.0.1:{port}\r\n");
    let foreign = "Origin: https://evil.example\r\n";
    let query = "{ documents { path } }";

    let host = "Host: evil.example\r\n";
    // Without a body: one that a refusal leaves unread could reset the
    // connection before the response is read.
    let refused = |headers: &str| http(port, "POST", "/graphql", headers).0;
    assert_eq!(refused(""), 401);
    for auth in [&bearer, &cookie] {
        assert_eq!(refused(&format!("{auth}{foreign}")), 403);
        assert_eq!(refused(&format!("{auth}{host}")), 403);
    }
    for auth in [&bearer, &cookie, &format!("{cookie}{own}")] {
        let docs = &graphql(port, auth, query)["documents"];
        assert_eq!(docs.as_array().unwrap().len(), 1);
    }
    // Queries, and so mutations, aren't run by following a link.
    let link = "/graphql?query=%7Bcapabilities%7BlocalDocuments%7D%7D";
    assert_ne!(http(port, "GET", link, &cookie).0, 200);

    let protocol = "Sec-WebSocket-Protocol: graphql-transport-ws\r\n";
    let ws = |headers: &str| websocket(port, "/graphql", &format!("{headers}{protocol}"));
    assert_eq!(ws(""), 401);
    assert_eq!(ws(&own), 401);
    assert_eq!(ws(&format!("{bearer}{foreign}")), 403);
    assert_eq!(ws(&format!("{cookie}{foreign}")), 403);
    assert_eq!(ws(&cookie), 403, "a browser always sends its origin");
    assert_eq!(ws(&format!("{bearer}{host}")), 403);
    assert_eq!(ws(&bearer), 101);
    assert_eq!(ws(&format!("{cookie}{own}")), 101);
    assert_eq!(websocket(port, "/graphql", &bearer), 400, "no subprotocol");
}

#[test]
fn graphql_lists_and_registers_documents() {
    let env = Env::new();
    let shared = env.doc("a", "shared");
    env.ok(&["commit", "-m", "write", &shared]);
    env.ok(&["comment", &shared, "add", "Why?"]);
    env.ok(&[
        "remote",
        &shared,
        "add",
        "origin",
        "http://127.0.0.1:1",
        "--doc-id",
        "abcdefghijkl",
    ]);
    let local = env.doc("b", "local");
    let gone = env.doc("c", "gone");
    std::fs::remove_file(&gone).unwrap();
    env.ok(&["daemon", "start"]);
    let (port, auth) = (env.port(), env.bearer());

    let list = |args: &str| {
        let fields = "id path title state dirty unresolvedCommentCount pendingSuggestionCount";
        let query = format!("{{ documents{args} {{ {fields} }} }}");
        let docs = graphql(port, &auth, &query)["documents"].take();
        docs.as_array().unwrap().clone()
    };
    let find = |docs: &[Value], file: &str| {
        // The index has the path with symlinks resolved.
        let doc = docs.iter().find(|d| {
            Path::new(d["path"].as_str().unwrap()).file_name() == Path::new(file).file_name()
        });
        doc.unwrap_or_else(|| panic!("no {file} in {docs:?}"))
            .clone()
    };
    // Read in the background, as only its own config names its remote.
    let mut docs = Vec::new();
    wait_for("the documents to be read", || {
        docs = list("");
        find(&docs, &shared)["state"] == "ACTIVE" && !find(&docs, &local)["dirty"].is_null()
    });
    assert_eq!(docs.len(), 3);
    let doc = find(&docs, &shared);
    assert_eq!(doc["title"], "Title of shared");
    assert_eq!(doc["dirty"], false);
    assert_eq!(doc["unresolvedCommentCount"], 1);
    assert_eq!(doc["pendingSuggestionCount"], 0);
    assert_eq!(find(&docs, &local)["state"], "COLD");
    assert_eq!(find(&docs, &local)["dirty"], true);
    assert_eq!(find(&docs, &gone)["state"], "MISSING");
    assert_eq!(list("(includeCold: false)").len(), 1);

    let query = "{ recentActivity(unresolvedOnly: true) { __typename
        ... on CommentActivity { snippet author documentTitle } } }";
    assert_eq!(
        graphql(port, &auth, query)["recentActivity"],
        serde_json::json!([{
            "__typename": "CommentActivity",
            "snippet": "Why?",
            "author": "Test",
            "documentTitle": "Title of shared",
        }])
    );
    let status = "{ daemonStatus { pid documentCount activeDocumentCount unreadDocumentCount } }";
    assert_eq!(
        graphql(port, &auth, status)["daemonStatus"],
        serde_json::json!({
            "pid": env.pid(), "documentCount": 3,
            "activeDocumentCount": 1, "unreadDocumentCount": 0,
        })
    );

    // Not by deleting the file, which the daemon has open.
    let conn = rusqlite::Connection::open(env.home().join("state.db")).unwrap();
    assert_eq!(conn.execute("DELETE FROM documents", []).unwrap(), 3);
    drop(conn);
    let register = |path: &str| {
        let path = Value::from(path);
        let query = format!("mutation {{ registerDocument(path: {path}) {{ id title }} }}");
        post_graphql(port, &auth, &query).1
    };
    let registered: Value = serde_json::from_str(&register(&local)).unwrap();
    let doc = &registered["data"]["registerDocument"];
    assert_eq!(doc["title"], "Title of local", "{registered}");
    let page = format!("/d/{}/api/doc", doc["id"].as_str().unwrap());
    assert_eq!(get_json(port, &page, &auth)["title"], "Title of local");
    // A session isn't enough: other local servers are sent its cookie.
    let (_, link) = split_link(&env.ok(&["open", "--no-open"]));
    let mutation = "mutation { registerDocument(path: \"/x.md\") { id } }";
    let (_, refused) = post_graphql(port, &sign_in(port, &link), mutation);
    assert!(refused.contains("needs the token"), "{refused}");
    assert!(register("local.md").contains("not absolute"));
    assert!(register(&gone).contains("file not found"));
}

#[test]
fn the_daemon_has_the_document_api() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    env.ok(&["commit", "-m", "write", &doc]);
    env.ok(&["comment", &doc, "add", "Why?"]);
    let (port, page) = split_url(&env.ok(&["open", "--no-open", &doc]));
    let (id, auth) = (page.strip_prefix("/d/").unwrap(), env.bearer());

    let fields = "id title revisions { message } comments { body status }";
    let query = format!(
        "{{ capabilities {{ features localDocuments }} defaultDocument {{ id }}
            document(id: \"{id}\") {{ {fields} }} workspaceDocuments {{ {fields} }}
            documents {{ id }} }}"
    );
    let found = graphql(port, &auth, &query);
    let expected = serde_json::json!({
        "id": id,
        "title": "Title of doc",
        "revisions": [{ "message": "write" }, { "message": "Initial revision" }],
        "comments": [{ "body": "Why?", "status": "ACTIVE" }],
    });
    assert_eq!(found["document"], expected);
    assert_eq!(found["defaultDocument"], Value::Null);
    assert_eq!(found["workspaceDocuments"], Value::from(vec![expected]));
    // The daemon's own.
    assert_eq!(found["documents"][0]["id"], id);
    assert_eq!(found["capabilities"]["localDocuments"], true);
    let features = &found["capabilities"]["features"];
    let expected = [
        "workspace",
        "assetsByRevision",
        "localDocuments",
        "backgroundSync",
        "documentControls",
    ];
    assert_eq!(*features, Value::from(expected.to_vec()));

    // One that was added since is found too.
    let other = env.doc("more", "other");
    let (_, page) = split_url(&env.ok(&["open", "--no-open", &other]));
    let id = page.strip_prefix("/d/").unwrap();
    let query = format!("{{ document(id: \"{id}\") {{ title }} }}");
    let found = graphql(port, &auth, &query);
    let expected = serde_json::json!({ "title": "Title of other" });
    assert_eq!(found["document"], expected);
}

#[test]
fn local_changes_reach_graphql_subscribers() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    let (port, page) = split_url(&env.ok(&["open", "--no-open", &doc]));
    let (id, auth) = (page.strip_prefix("/d/").unwrap(), env.bearer());

    let all = "subscription { daemonEvents { type documentId
        document { title head dirty unresolvedCommentCount }
        activity { __typename ... on CommentActivity { snippet } } } }";
    let one = format!("subscription {{ documentEvents(docId: \"{id}\") {{ type head }} }}");

    // On its own first, as following one document also watches its files.
    let mut daemon = Events::subscribe(port, &auth, "daemonEvents", all);
    env.ok(&["commit", "-m", "write", &doc]);
    let event = daemon.wait_for("daemonEvents", |e| e["document"]["dirty"] == false);
    assert_eq!(
        (&event["type"], &event["documentId"]),
        (&"DOCUMENT_UPDATED".into(), &id.into())
    );
    env.ok(&["comment", &doc, "add", "From the terminal"]);
    let commented = |snippet: &'static str| move |e: &Value| e["activity"][0]["snippet"] == snippet;
    let event = daemon.wait_for("daemonEvents", commented("From the terminal"));
    assert_eq!(event["document"]["unresolvedCommentCount"], 1);
    // Through the daemon, as the web UI does.
    // The length counts the line break `http` adds.
    let json = "Content-Type: application/json\r\nContent-Length: 29\r\n";
    let body = format!("{auth}{json}\r\n{{\"body\":\"From the browser\"}}");
    let comments = format!("{page}/api/comments");
    assert_eq!(http(port, "POST", &comments, &body).0, 201);
    let event = daemon.wait_for("daemonEvents", commented("From the browser"));
    assert_eq!(event["document"]["unresolvedCommentCount"], 2);

    let mut document = Events::subscribe(port, &auth, "documentEvents", &one);
    std::fs::write(&doc, "# New title\n").unwrap();
    env.ok(&["commit", "-m", "rename", &doc]);
    let event = daemon.wait_for("daemonEvents", |e| {
        e["document"]["title"] == "New title" && e["document"]["dirty"] == false
    });
    let head = event["document"]["head"].clone();
    document.wait_for("documentEvents", |e| {
        e["type"] == "CONTENT_CHANGED" && e["head"] == head
    });
    env.ok(&["comment", &doc, "add", "Again"]);
    document.wait_for("documentEvents", |e| e["type"] == "REVIEW_CHANGED");
    // A comment changes neither the text nor the revision.
    let mut document = Events::subscribe(port, &auth, "documentEvents", &one);
    env.ok(&["comment", &doc, "add", "Once more"]);
    let event = document.wait_for("documentEvents", |_| true);
    assert_eq!(event["type"], "REVIEW_CHANGED");
    std::fs::write(&doc, "# Newer title\n").unwrap();
    let event = document.wait_for("documentEvents", |e| e["type"] != "REVIEW_CHANGED");
    assert_eq!(event["type"], "CONTENT_CHANGED");

    env.doc("more", "another");
    daemon.wait_for("daemonEvents", |e| e["type"] == "DOCUMENT_ADDED");

    let path = Value::from(doc.as_str());
    let mutation = format!("mutation {{ registerDocument(path: {path}) {{ id }} }}");
    let registered = Events::subscribe_raw(port, &auth, &mutation).next();
    assert_eq!(registered["payload"]["data"]["registerDocument"]["id"], id);

    let unknown = "subscription { documentEvents(docId: \"nope\") { type } }";
    let mut unknown = Events::subscribe_raw(port, &auth, unknown);
    assert!(unknown.next().to_string().contains("document not found"));
}

/// Every file under `dir` with its content, except the lock.
fn files_in(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_in(&path));
        } else if path.file_name().unwrap() != "lock" {
            found.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
    found
}

#[test]
fn documents_are_pinned_archived_and_forgotten_without_touching_their_files() {
    let env = Env::new();
    let (doc, _other) = (env.doc("a", "doc"), env.doc("b", "other"));
    env.ok(&["commit", "-m", "write", &doc]);
    env.ok(&["comment", &doc, "add", "Why?"]);
    env.ok(&["daemon", "start"]);
    let id = |env: &Env| {
        let index = env.index();
        index
            .iter()
            .find(|e| e.0.ends_with("doc.md"))
            .unwrap()
            .1
            .clone()
    };
    let old = id(&env);
    let first = files_in(&env.tmp.path().join("a"));
    let run = |query: &str| graphql(env.port(), &env.bearer(), query);
    let set = |what: &str, id: &str, arg: &str| {
        run(&format!(
            "mutation {{ {what}(docId: \"{id}\", {arg}) {{ state pinned archived }} }}"
        ))[what]
            .take()
    };
    let capabilities = run("{ capabilities { documentControls } }");
    assert_eq!(capabilities["capabilities"]["documentControls"], true);
    assert_eq!(
        set("setDocumentPinned", &old, "pinned: true")["pinned"],
        true
    );
    let archived = set("setDocumentArchived", &old, "archived: true");
    let expected = serde_json::json!({"state": "ARCHIVED", "pinned": true, "archived": true});
    assert_eq!(archived, expected);

    assert_eq!(files_in(&env.tmp.path().join("a")), first);

    env.ok(&["daemon", "restart"]);
    let count = |args: &str| {
        let docs = run(&format!("{{ documents{args} {{ id }} }}"));
        docs["documents"].as_array().unwrap().len()
    };
    assert_eq!((count(""), count("(includeArchived: true)")), (1, 2));
    // `other` is Cold, which an archived document isn't.
    assert_eq!(count("(includeCold: false, includeArchived: true)"), 1);
    assert_eq!(count("(includeCold: false)"), 0);
    let listed = run("{ documents(includeArchived: true) { id state pinned archived } }");
    let listed = listed["documents"].as_array().unwrap();
    let kept = listed.iter().find(|d| d["id"] == old.as_str()).unwrap();
    assert_eq!(
        (&kept["state"], &kept["pinned"]),
        (&"ARCHIVED".into(), &true.into())
    );
    let activity = "{ recentActivity(unresolvedOnly: true) { __typename } }";
    assert_eq!(run(activity)["recentActivity"], serde_json::json!([]));
    let err = env.fails(&["daemon", "sync", &doc]);
    assert!(err.contains("archived"), "{err}");
    // Its page still opens.
    let page = |id: &str| {
        http(
            env.port(),
            "GET",
            &format!("/d/{id}/api/doc"),
            &env.bearer(),
        )
        .0
    };
    assert_eq!(page(&old), 200);
    // Writing to it doesn't bring it back.
    env.ok(&["comment", &doc, "add", "Put away"]);
    let before = files_in(&env.tmp.path().join("a"));
    assert_eq!(count(""), 1);

    set("setDocumentArchived", &old, "archived: false");
    wait_for("the comment", || {
        run(activity)["recentActivity"].as_array().unwrap().len() == 2
    });

    let forget = format!("mutation {{ forgetDocument(docId: \"{old}\") }}");
    assert_eq!(run(&forget)["forgetDocument"], true);
    assert_eq!((count("(includeArchived: true)"), page(&old)), (1, 404));
    let again = post_graphql(env.port(), &env.bearer(), &forget).1;
    assert!(again.contains("document not found"), "{again}");
    assert_eq!(files_in(&env.tmp.path().join("a")), before);

    env.ok(&["comment", &doc, "add", "Listed again"]);
    let new = id(&env);
    assert_ne!(new, old);
    assert_eq!((page(&new), page(&old)), (200, 404));
}

#[test]
fn a_relocated_document_keeps_its_page() {
    let env = Env::new();
    let (doc, other) = (env.doc("a", "doc"), env.doc("b", "other"));
    let (port, page) = split_url(&env.ok(&["open", "--no-open", &doc]));
    let auth = env.bearer();
    let id = page.strip_prefix("/d/").unwrap();
    let relocate = |path: &str| {
        let path = Value::from(path);
        let query = format!(
            "mutation {{ relocateDocument(docId: \"{id}\", path: {path}) {{ id title state }} }}"
        );
        let body = post_graphql(port, &auth, &query).1;
        serde_json::from_str::<Value>(&body).unwrap()
    };
    let refused = |path: &str| relocate(path)["errors"][0]["message"].to_string();
    assert!(refused(&other).contains("still at"));

    let dir = env.tmp.path();
    let new = dir.join("moved/renamed.md");
    std::fs::create_dir(dir.join("moved")).unwrap();
    std::fs::rename(&doc, &new).unwrap();
    std::fs::rename(dir.join("a/.verso.doc"), dir.join("moved/.verso.renamed")).unwrap();
    assert!(refused(&other).contains("already in the list"));
    assert!(refused("moved/renamed.md").contains("not absolute"));
    std::fs::write(dir.join("plain.md"), "# Plain\n").unwrap();
    let error = refused(dir.join("plain.md").to_str().unwrap());
    assert!(error.contains("no store found"), "{error}");

    let moved = relocate(new.to_str().unwrap());
    let moved = &moved["data"]["relocateDocument"];
    assert_eq!(
        (&moved["id"], &moved["title"]),
        (&id.into(), &"Title of doc".into())
    );
    let shown = get_json(port, &format!("{page}/api/doc"), &auth);
    assert_eq!(shown["filename"], "renamed.md");
    env.ok(&["daemon", "restart"]);
    let shown = get_json(env.port(), &format!("{page}/api/doc"), &env.bearer());
    assert_eq!(shown["filename"], "renamed.md");
}

/// Reading a named pipe would never end, so it is never added to the index.
#[cfg(unix)]
#[test]
fn a_named_pipe_is_no_document() {
    let env = Env::new();
    let doc = env.doc("a", "doc");
    env.ok(&["open", "--no-open", &doc]);
    let pipe = env.doc("b", "pipe");
    env.ok(&["daemon", "stop"]);
    std::fs::remove_file(env.home().join("state.db")).unwrap();
    std::fs::remove_file(&pipe).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    env.ok(&["open", "--no-open", &doc]);
    let error = env.fails(&["open", "--no-open", &pipe]);
    assert!(error.contains("not a regular file"), "{error}");
    let query = format!("mutation {{ registerDocument(path: {pipe:?}) {{ id }} }}");
    let error = post_graphql(env.port(), &env.bearer(), &query).1;
    assert!(error.contains("not a regular file"), "{error}");
    assert_eq!(env.index().len(), 1);
}

/// Other local servers are sent the session cookie. With it, one must not be
/// able to have the daemon serve a document of its choice.
#[test]
fn a_session_relocates_a_document_only_to_the_same_one() {
    let env = Env::new();
    let (shared, local) = (env.doc("a", "shared"), env.doc("b", "local"));
    let nowhere = "http://127.0.0.1:9";
    set_origin(&env, &shared, nowhere);
    let (port, link) = split_link(&env.ok(&["open", "--no-open", &shared]));
    let (cookie, bearer) = (sign_in(port, &link), env.bearer());
    env.ok(&["open", "--no-open", &local]);
    let id = |name: &str| {
        let index = env.index();
        let found = index.iter().find(|e| e.0.ends_with(name));
        found.unwrap_or_else(|| panic!("no {name}")).1.clone()
    };
    let (shared_id, local_id) = (id("shared.md"), id("local.md"));

    let dir = env.tmp.path();
    let to = |name: &str| dir.join(name).to_str().unwrap().to_string();
    std::fs::rename(dir.join("a"), dir.join("a2")).unwrap();
    std::fs::rename(dir.join("b"), dir.join("b2")).unwrap();
    // A document that the daemon doesn't know, as it is made with another home.
    let private = Env::new();
    let secret = private.doc("c", "secret");
    let relocate = |auth: &str, id: &str, path: &str| {
        let path = Value::from(path);
        let query =
            format!("mutation {{ relocateDocument(docId: \"{id}\", path: {path}) {{ id }} }}");
        let body: Value = serde_json::from_str(&post_graphql(port, auth, &query).1).unwrap();
        match body["errors"][0]["message"].as_str() {
            Some(error) => Err(error.to_string()),
            None => Ok(body["data"]["relocateDocument"]["id"].clone()),
        }
    };
    let plain = to("plain.md");
    std::fs::write(&plain, "# Plain\n").unwrap();
    let page = |id: &str| {
        let path = format!("/d/{id}/api/doc");
        http(port, "GET", &path, &bearer)
    };
    for id in [&shared_id, &local_id] {
        // The same answer whether or not there is a document.
        for path in [&secret, &plain, &to("none.md")] {
            let error = relocate(&cookie, id, path).unwrap_err();
            assert!(error.contains("can't confirm from here"), "{error}");
            assert!(error.contains("verso daemon relocate"), "{error}");
        }
        assert!(!page(id).1.contains("Title of secret"));
    }
    assert!(!env.index().iter().any(|e| e.0.ends_with("secret.md")));

    // The remote in its config is the one in the index.
    let moved = relocate(&cookie, &shared_id, &to("a2/shared.md"));
    assert_eq!(moved, Ok(shared_id.as_str().into()));
    assert!(page(&shared_id).1.contains("Title of shared"));

    // Without a remote there is nothing to compare: with the command, or the
    // token.
    let new = to("b2/local.md");
    assert!(relocate(&cookie, &local_id, &new).is_err());
    env.ok(&["daemon", "relocate", &local, &new]);
    assert_eq!(id("b2/local.md"), local_id);
    wait_for("the daemon to notice", || {
        page(&local_id).1.contains("Title of local")
    });
    std::fs::rename(dir.join("b2"), dir.join("b3")).unwrap();
    let moved = relocate(&bearer, &local_id, &to("b3/local.md"));
    assert_eq!(moved, Ok(local_id.as_str().into()));
    let error = env.fails(&["daemon", "relocate", &to("none.md"), &new]);
    assert!(error.contains("no document in the list was at"), "{error}");
}

/// What `verso commit` records for an image is what the page asks for later.
#[test]
fn the_daemon_sends_the_image_that_a_revision_was_committed_with() {
    let env = Env::new();
    let doc = env.doc("a", "doc");
    let assets = Path::new(&doc).with_file_name("assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(&doc, "![x](./assets/\u{e9}.svg)\n").unwrap();
    for text in ["old", "new"] {
        std::fs::write(assets.join("\u{e9}.svg"), text).unwrap();
        env.ok(&["commit", &doc, "-m", text]);
    }
    std::fs::write(assets.join("\u{e9}.svg"), "on disk").unwrap();
    let (port, page) = split_url(&env.ok(&["open", "--no-open", &doc]));
    let auth = env.bearer();
    let image = |query: &str| {
        let path = format!("{page}/assets/%C3%A9.svg{query}");
        http(port, "GET", &path, &auth)
    };
    let revisions = get_json(port, &format!("{page}/api/revisions"), &auth);
    for text in ["old", "new"] {
        let mut list = revisions.as_array().unwrap().iter();
        let revision = list.find(|r| r["message"] == text).unwrap();
        let rev_id = revision["rev_id"].as_str().unwrap();
        assert_eq!(image(&format!("?rev={rev_id}")), (200, text.to_string()));
    }
    assert_eq!(image(""), (200, "on disk".to_string()));
    assert_eq!(image("?rev=ffffffff").0, 404);

    // The daemon has no document at `/assets/`, so there is no revision of one.
    let rev_id = revisions[0]["rev_id"].as_str().unwrap();
    for accept in ["image/*", "text/html"] {
        let headers = format!("{auth}Accept: {accept}\r\n");
        let status = |query| {
            http(
                port,
                "GET",
                &format!("/assets/%C3%A9.svg?{query}"),
                &headers,
            )
            .0
        };
        assert_eq!(status(format!("rev={rev_id}")), 404, "{accept}");
        assert_eq!(status("rev=nope".to_string()), 400, "{accept}");
    }
}

/// The list is where an archived or missing document can be brought back.
#[test]
fn the_daemons_root_is_the_list_unless_there_is_one_document_to_show() {
    let env = Env::new();
    let doc = env.doc("a", "doc");
    let (port, page) = split_url(&env.ok(&["open", "--no-open", &doc]));
    let auth = env.bearer();
    let id = page.strip_prefix("/d/").unwrap();
    let location = |path: &str| {
        let (_, head, _) = http_full(port, "GET", path, &auth);
        let location = head.lines().find_map(|l| l.strip_prefix("location: "));
        location.unwrap_or_default().to_string()
    };
    let root = || location("/");
    assert_eq!(root(), page);
    // A link to a revision stays one.
    assert_eq!(
        location("/?x=1&rev=0123abcd"),
        format!("{page}?rev=0123abcd")
    );
    let archive = |on: bool| {
        let query =
            format!("mutation {{ setDocumentArchived(docId: \"{id}\", archived: {on}) {{ id }} }}");
        graphql(port, &auth, &query);
    };
    archive(true);
    assert_eq!(root(), "/home");
    archive(false);
    assert_eq!(root(), page);
    // Without its store it is missing too.
    let store = env.tmp.path().join("a/.verso.doc");
    std::fs::rename(&store, env.tmp.path().join("kept")).unwrap();
    assert_eq!(root(), "/home");
    std::fs::rename(env.tmp.path().join("kept"), &store).unwrap();
    assert_eq!(root(), page);
    std::fs::remove_file(&doc).unwrap();
    assert_eq!(root(), "/home");
}

/// The `documents` query counts what the CLI adds while the daemon runs.
#[test]
fn documents_count_comments_and_suggestions_made_elsewhere() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    let (port, _) = split_url(&env.ok(&["open", "--no-open", &doc]));
    let auth = env.bearer();
    env.ok(&["commit", &doc]);
    env.ok(&["comment", &doc, "add", "hi"]);
    env.ok(&["suggest", &doc, "create", "--line", "1", "# New"]);
    let query = "{ documents { unresolvedCommentCount pendingSuggestionCount } }";
    let counts = serde_json::json!([{"unresolvedCommentCount": 1, "pendingSuggestionCount": 1}]);
    wait_for("the counts", || {
        graphql(port, &auth, query)["documents"] == counts
    });
}

/// A running daemon learns of documents and changes from the index.
#[test]
fn commands_that_write_record_the_document() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    let records = |args: &[&str]| {
        env.delete_index();
        env.ok(args);
        env.home().join("state.db").exists()
    };
    // With `.md` or without.
    for name in ["new.md", "bare"] {
        assert!(records(&["new", name]), "{name}");
    }
    assert!(records(&["migrate", "bare"]));
    assert!(records(&["commit", "-m", "write", &doc]));
    assert!(records(&["comment", &doc, "add", "hi"]));
    assert!(!records(&["comment", &doc, "list"]));
    assert!(records(&[
        "suggest", &doc, "create", "--line", "1", "# New"
    ]));
    assert!(!records(&["suggest", &doc, "list"]));
    let url = "http://127.0.0.1:1";
    let add = [
        "remote",
        &doc,
        "add",
        "origin",
        url,
        "--doc-id",
        "abcdefghijkl",
    ];
    assert!(records(&add));
    assert!(!records(&["remote", &doc, "list"]));
    assert!(records(&["remote", &doc, "remove", "origin"]));
    assert!(records(&["migrate", &doc]));

    env.ok(&["pack", &doc]);
    let bundle = Path::new(&doc).with_extension("verso");
    let copy = env.tmp.path().join("copy.verso");
    std::fs::copy(bundle, &copy).unwrap();
    assert!(records(&["unpack", copy.to_str().unwrap()]));
    let index = env.index();
    assert!(index[0].0.ends_with("copy.md"), "{index:?}");
}

#[test]
fn processes_starting_at_once_import_the_old_index_once() {
    let env = Env::new();
    let docs: Vec<String> = (0..6).map(|i| env.doc("docs", &format!("d{i}"))).collect();
    env.delete_index();
    // The first has no ID yet, and there is a line that isn't JSON.
    let mut lines = vec!["{\"path\": \"/cut/sho".to_string()];
    for (i, doc) in docs.iter().enumerate() {
        let id = (i > 0).then(|| format!("AAAAAAAAAAA{i}"));
        lines.push(
            serde_json::json!({"path": doc, "slug": "d", "last_seen": "2026-01-01T00:00:00.000Z",
                "local_id": id, "doc_id": format!("remote{i}")})
            .to_string(),
        );
    }
    let content = lines.join("\n");
    std::fs::write(env.home().join("index.jsonl"), &content).unwrap();

    let mut commands = vec![vec!["recent"]; 4];
    for doc in &docs {
        commands.extend([vec!["status", doc], vec!["comment", doc, "add", "hi"]]);
    }
    env.ok_at_once(&commands);

    let index = env.index();
    assert_eq!(index.len(), docs.len(), "{index:?}");
    for (i, (path, id, doc_id)) in index.iter().enumerate() {
        assert!(Path::new(path).ends_with(format!("docs/d{i}.md")), "{path}");
        assert!(i == 0 || *id == format!("AAAAAAAAAAA{i}"), "{id}");
        assert_eq!(doc_id.as_deref(), Some(&*format!("remote{i}")));
    }
    assert!(!env.home().join("index.jsonl").exists());
    let migrated = env.home().join("index.jsonl.migrated");
    assert_eq!(std::fs::read_to_string(migrated).unwrap(), content);

    // Links from before still open.
    let (_, page) = split_url(&env.ok(&["open", "--no-open", &docs[3]]));
    assert_eq!(page, "/d/AAAAAAAAAAA3");
}

#[test]
fn processes_writing_at_once_lose_nothing() {
    let env = Env::new();
    // Not `doc`, which would create the index.
    let new: Vec<String> = (0..12).map(|i| format!("new{i}.md")).collect();
    env.ok_at_once(&new.iter().map(|f| vec!["new", f]).collect::<Vec<_>>());
    let before = env.index();
    assert_eq!(before.len(), new.len(), "{before:?}");

    // Three each for four of them, and some more documents.
    let more: Vec<String> = (0..4).map(|i| format!("more{i}.md")).collect();
    let mut commands: Vec<_> = more.iter().map(|f| vec!["new", f]).collect();
    for _ in 0..3 {
        commands.extend(new.iter().take(4).map(|f| vec!["status", f]));
    }
    env.ok_at_once(&commands);
    let after = env.index();
    assert_eq!(after.len(), new.len() + more.len(), "{after:?}");
    assert!(before.iter().all(|row| after.contains(row)), "{after:?}");
}

/// Commands that only record a document go on without the index; those that
/// are about the index say what's wrong.
#[test]
fn an_index_from_a_newer_verso_is_left_alone() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    let db = env.home().join("state.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.pragma_update(None, "user_version", 99).unwrap();
    drop(conn);
    let before = std::fs::read(&db).unwrap();

    let out = env.run(&["commit", "-m", "write", &doc]);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("warning: could not update"), "{stderr}");
    assert!(stderr.contains("newer version of verso"), "{stderr}");
    let error = env.fails(&["recent"]);
    assert!(error.contains("newer version of verso"), "{error}");
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

/// A document whose lock is held must not hold up queries, or stopping.
#[test]
fn a_locked_document_does_not_hold_up_the_daemon() {
    let env = Env::new();
    let doc = env.doc("docs", "doc");
    let store = Path::new(&doc).with_file_name(".verso.doc");
    let lock = std::fs::File::open(store.join("lock")).unwrap();
    lock.lock().unwrap();
    env.ok(&["daemon", "start"]);
    let pid = env.pid();
    let started = Instant::now();
    let query = "{ documents { unresolvedCommentCount } }";
    let docs = graphql(env.port(), &env.bearer(), query);
    assert!(docs["documents"][0]["unresolvedCommentCount"].is_null());
    env.ok(&["daemon", "stop"]);
    // The CLI kills a daemon that takes 5 seconds.
    assert!(started.elapsed() < Duration::from_secs(5), "pid {pid}");
}

/// A remote that holds what the document at `file` has committed (its
/// revisions and contributors), and counts the pushes it is sent. It takes only
/// those that don't move its head.
fn store_remote(file: &str) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use base64::Engine as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let pushes = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = pushes.clone();
    let file = PathBuf::from(file);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let pull = move || {
        let store = verso_core::store::Store::open_for_file(&file).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let mut objects = Vec::new();
        let mut next = vec![head.clone()];
        while let Some(id) = next.pop() {
            let rev = store.read_revision(&id).unwrap();
            let content = store.read_object(&rev.content_hash).unwrap();
            objects.push(serde_json::json!({
                "revisionData": rev.to_storage_format(),
                "contentBlob": base64::engine::general_purpose::STANDARD.encode(content),
            }));
            next.extend(rev.parents);
        }
        serde_json::json!({
            "head": head, "objects": objects, "comments": [], "suggestions": [],
            "assetBlobs": [], "contributors": store.read_contributors().unwrap(),
        })
    };
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let answer = move |axum::Json(req): axum::Json<Value>| {
                let (pull, counter) = (pull.clone(), counter.clone());
                async move {
                    let query = req["query"].as_str().unwrap_or_default();
                    if query.contains("push(") {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                    let mut data = serde_json::json!({ "pull": pull() });
                    let head = &req["variables"]["input"]["newHead"];
                    if query.contains("push(") && *head == data["pull"]["head"] {
                        data["push"] = serde_json::json!({ "head": head, "revisionCount": 1 });
                    }
                    if query.contains("createDocument(") {
                        let head = data["pull"]["head"].clone();
                        data["createDocument"] =
                            serde_json::json!({ "id": "sharedabcdef", "head": head });
                    }
                    axum::Json(serde_json::json!({ "data": data }))
                }
            };
            let app = axum::Router::new().route("/graphql", axum::routing::post(answer));
            listener.set_nonblocking(true).unwrap();
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    (url, pushes)
}

/// Point `file`'s `origin` at `url`, and let the daemon upload to it.
fn set_origin(env: &Env, file: &str, url: &str) {
    set_undecided_origin(env, file, url);
    env.ok(&["daemon", "allow", file]);
}

fn set_undecided_origin(env: &Env, file: &str, url: &str) {
    let _ = env.run(&["remote", file, "remove", "origin"]);
    env.ok(&[
        "remote",
        file,
        "add",
        "origin",
        url,
        "--doc-id",
        "abcdefghijkl",
    ]);
}

#[test]
fn daemon_sync_syncs_a_document_and_reports_its_state() {
    let env = Env::new();
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "write", &file]);

    let err = env.fails(&["daemon", "sync", &file]);
    assert!(err.contains("no remote"), "{err}");

    let (url, pushes) = store_remote(&file);
    set_origin(&env, &file, &url);
    assert_eq!(env.ok(&["daemon", "sync", &file]), "Already up to date.\n");
    assert_eq!(pushes.load(std::sync::atomic::Ordering::SeqCst), 0);

    let (port, auth) = (env.port(), env.bearer());
    let docs = graphql(port, &auth, "{ documents { id path syncState } }");
    let doc = docs["documents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["path"].as_str().unwrap().ends_with("/a/plan.md"))
        .unwrap()
        .clone();
    assert_eq!(doc["syncState"], "SYNCED", "{doc}");
    let id = doc["id"].as_str().unwrap();
    let query = format!("{{ documentSync(docId: \"{id}\") {{ state headChange pushed }} }}");
    let last = graphql(port, &auth, &query)["documentSync"].take();
    assert_eq!(
        last,
        serde_json::json!({ "state": "SYNCED", "headChange": "UNCHANGED", "pushed": false })
    );

    // The page's sync indicator shows the same.
    let status = || get_json(port, &format!("/d/{id}/api/sync-status"), &auth);
    assert_eq!(status()["state"], "synced", "{}", status());

    // A remote that can't be reached fails the sync.
    set_origin(&env, &file, "http://127.0.0.1:1");
    env.fails(&["daemon", "sync", &file]);
    assert_eq!(status()["state"], "error", "{}", status());
    env.ok(&["daemon", "exclude", &file]);
    wait_for("the exclusion", || status()["enabled"] == false);
    // Enabled before the first try, or pages would stop asking.
    env.ok(&["daemon", "include", &file]);
    wait_for("the inclusion", || status()["enabled"] == true);
}

/// The printed command shows the text that the merge discarded.
#[test]
fn daemon_sync_names_the_losing_revision() {
    let env = Env::new();
    let dir = env.tmp.path();
    let long: String = (0..=2000).map(|i| format!("- item {i}\n")).collect();
    for (name, ours, says) in [
        ("overlap", "Ours.\n".to_string(), "1 overlapping edit(s)"),
        (
            "capped",
            format!("Base.\n\n{long}"),
            "replaced the whole document",
        ),
    ] {
        let file = env.doc(name, "plan");
        std::fs::write(&file, "# Plan\n\nBase.\n").unwrap();
        env.ok(&["commit", "-m", "base", &file]);
        let copy = format!("{name}-remote");
        copy_dir(&dir.join(name), &dir.join(&copy));
        let remote = dir.join(copy).join("plan.md").to_str().unwrap().to_string();
        std::fs::write(&remote, "# Plan\n\nTheirs.\n").unwrap();
        env.ok(&["commit", "-m", "theirs", &remote]);
        // Later than the remote's, so this side wins.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&file, format!("# Plan\n\n{ours}")).unwrap();
        env.ok(&["commit", "-m", "ours", &file]);

        let (url, _) = store_remote(&remote);
        set_origin(&env, &file, &url);
        // This remote doesn't take new revisions.
        let config = Path::new(&file).with_file_name(".verso.plan/config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!("{text}\n[sync]\nauto_push = false\n")).unwrap();
        let out = env.ok(&["daemon", "sync", &file]);
        // The daemon may have merged by itself before it was asked to. Then
        // only its log says so.
        let log = std::fs::read_to_string(env.home().join("daemon.log")).unwrap();
        assert!(log.contains(says), "{name}: {log}");
        let out = if out.contains("Merged") { out } else { log };
        assert!(out.contains(says), "{name}: {out}");
        let (_, command) = out.rsplit_once("recover with: verso show ").unwrap();
        let rev = command.lines().next().unwrap().rsplit(' ').next().unwrap();
        let shown = env.ok(&["show", &file, rev]);
        assert!(shown.contains("Theirs."), "{name}: {shown}");
    }
}

#[test]
fn daemon_sync_leaves_uncommitted_edits_and_conflicts_alone() {
    let env = Env::new();
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "write", &file]);
    // A copy of it that has moved on.
    let dir = env.tmp.path();
    copy_dir(&dir.join("a"), &dir.join("r"));
    let ahead = dir.join("r/plan.md").to_str().unwrap().to_string();
    std::fs::write(&ahead, "# Title of plan\n\nMore.\n").unwrap();
    env.ok(&["commit", "-m", "more", &ahead]);

    let (url, _) = store_remote(&ahead);
    set_origin(&env, &file, &url);
    std::fs::write(&file, "# Title of plan\n\nTyping.\n").unwrap();
    let head = std::fs::read_to_string(dir.join("a/.verso.plan/HEAD")).unwrap();
    let out = env.run(&["daemon", "sync", &file]);
    assert!(out.status.success(), "{out:?}");
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("weren't brought in"), "{err}");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "# Title of plan\n\nTyping.\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("a/.verso.plan/HEAD")).unwrap(),
        head
    );

    // A remote whose history is unrelated. Another author, or its first
    // revision would be the same as this one's.
    std::fs::create_dir_all(dir.join("u")).unwrap();
    let other = dir.join("u/plan.md").to_str().unwrap().to_string();
    for args in [&["new", &other][..], &["commit", "-m", "other", &other]] {
        let mut cmd = env.command(Path::new(VERSO), args);
        let out = cmd
            .env("VERSO_AUTHOR_EMAIL", "other@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        std::fs::write(&other, "# Another plan\n").unwrap();
    }
    let (url, _) = store_remote(&other);
    // Before the commit: the running daemon syncs that by itself, and would
    // merge what the first remote has.
    set_origin(&env, &file, &url);
    env.ok(&["commit", "-m", "typed", &file]);
    let head = std::fs::read_to_string(dir.join("a/.verso.plan/HEAD")).unwrap();
    let err = env.fails(&["daemon", "sync", &file]);
    assert!(err.contains("unrelated"), "{err}");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "# Title of plan\n\nTyping.\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("a/.verso.plan/HEAD")).unwrap(),
        head
    );
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

#[test]
fn commits_are_pushed_by_a_running_daemon_unless_that_is_turned_off() {
    use std::sync::atomic::Ordering;
    let env = Env::new();
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "write", &file]);
    // The mock never moves on, so every sync has something to push.
    let dir = env.tmp.path();
    copy_dir(&dir.join("a"), &dir.join("r"));
    let (url, pushes) = store_remote(dir.join("r/plan.md").to_str().unwrap());
    set_origin(&env, &file, &url);
    let pushes = || pushes.load(Ordering::SeqCst);
    let commit = |text: &str| {
        std::fs::write(&file, format!("# Title of plan\n\n{text}\n")).unwrap();
        let out = env.run(&["commit", "-m", text, &file]);
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(stdout.starts_with('[') && stdout.lines().count() == 1);
        String::from_utf8(out.stderr).unwrap()
    };

    assert_eq!(commit("No daemon"), "", "as before without a daemon");
    env.ok(&["daemon", "exclude", &file]);
    assert!(!env.home().join("daemon.json").exists(), "starts no daemon");
    env.ok(&["daemon", "start"]);
    assert_eq!(commit("Excluded"), "");
    let err = env.fails(&["daemon", "sync", &file]);
    assert!(err.contains("verso daemon include"), "{err}");
    let (port, auth) = (env.port(), env.bearer());
    let list = "{ documents { id } all: documents(includeExcluded: true) { id state } }";
    let docs = graphql(port, &auth, list);
    let listed = docs["all"].as_array().unwrap();
    let id = listed.iter().find(|d| d["state"] == "EXCLUDED").unwrap()["id"].clone();
    let shown = docs["documents"].as_array().unwrap();
    assert!(shown.iter().all(|d| d["id"] != id), "{docs}");
    assert_eq!(pushes(), 0);

    let include =
        format!("mutation {{ setDocumentSyncExcluded(docId: {id}, excluded: false) {{ state }} }}");
    let included = graphql(port, &auth, &include);
    assert_eq!(included["setDocumentSyncExcluded"]["state"], "ACTIVE");
    wait_for("the push", || pushes() > 0);
    let before = pushes();
    assert_eq!(commit("Shared"), "syncing to origin\n");
    wait_for("the push of a commit", || pushes() > before);
    let status = env.ok(&["daemon", "status"]);
    assert!(status.contains("active syncs: 1"), "{status}");

    let config = Path::new(&file).with_file_name(".verso.plan/config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    // Including it left the section there.
    let text = text.replace("[sync]\n", "[sync]\nauto_push = false\n");
    std::fs::write(&config, text).unwrap();
    // The last sync that may still push has to be over.
    let out = env.ok(&["daemon", "sync", &file]);
    assert!(out.contains("run `verso push`"), "{out}");
    let before = pushes();
    assert_eq!(commit("Kept"), "");
    assert_eq!(
        graphql(port, &auth, "mutation { syncAll }")["syncAll"],
        true
    );
    let out = env.ok(&["daemon", "sync", &file]);
    assert!(out.contains("run `verso push`"), "{out}");
    assert_eq!(pushes(), before);
}

/// The name in the last record of the contributor with `email` in `file`'s store.
fn recorded_name(file: &str, email: &str) -> String {
    let store = Store::open_for_file(Path::new(file)).unwrap();
    let id = compute_contributor_id(email);
    let all = store.read_contributors().unwrap();
    all.into_iter().find(|c| c.id == id).unwrap().name
}

/// Record the contributor with `email` under `name` in `file`'s store.
fn record_name(file: &str, email: &str, name: &str) {
    let store = Store::open_for_file(Path::new(file)).unwrap();
    store
        .append_contributor(&contributor_for(name.into(), email.into(), None))
        .unwrap();
}

/// A document whose remote still has the author's earlier name, and has a new
/// one of somebody else's. Returns its file and the number of pushes. Only with
/// `is_saved` is the author in the document's config.
fn renamed_author(
    env: &Env,
    is_saved: bool,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "write", &file]);
    record_name(&file, "bob@example.com", "Bob");
    let copy = env.tmp.path().join("remote");
    copy_dir(Path::new(&file).parent().unwrap(), &copy);
    let remote = copy.join("plan.md").to_str().unwrap().to_string();
    record_name(&remote, "bob@example.com", "Robert");

    let new_name = "New Name <test@example.com>";
    env.ok(&["config", &file, "set", "author", new_name]);
    record_name(&file, "test@example.com", "New Name");
    if !is_saved {
        // As for a document that only the browser writes to.
        let config = Path::new(&file).with_file_name(".verso.plan/config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        let (start, rest) = text.split_once("[author]\n").unwrap();
        let rest = rest.find("\n[").map_or("", |end| &rest[end..]);
        std::fs::write(&config, format!("{start}{rest}")).unwrap();
    }
    let (url, pushes) = store_remote(&remote);
    set_origin(env, &file, &url);
    (file, pushes)
}

/// The name recorded here for the author that a commit would have outlives the
/// remote's earlier one, whether the author is saved in the document or comes
/// from elsewhere. Of anybody else, the remote's name is taken.
#[test]
fn a_pull_and_a_sync_keep_the_authors_new_name() {
    use std::sync::atomic::Ordering;
    let (pull, sync): (&[&str], &[&str]) = (&["pull"], &["daemon", "sync"]);
    for (command, is_saved) in [(pull, true), (pull, false), (sync, true), (sync, false)] {
        let env = Env::new();
        let (file, pushes) = renamed_author(&env, is_saved);
        env.ok(&[command, &[file.as_str()]].concat());
        let names = ["test@example.com", "bob@example.com"].map(|e| recorded_name(&file, e));
        assert_eq!(names, ["New Name", "Robert"], "{command:?}, {is_saved}");
        // A pull sends nothing. The next push brings the remote the name.
        let is_pushed = pushes.load(Ordering::SeqCst) > 0;
        assert_eq!(is_pushed, command == sync, "{command:?}, {is_saved}");
    }
}

/// Replicas whose names for one author differ don't push over each other on
/// every poll: a name is pushed once.
#[test]
fn serve_pushes_the_name_of_an_author_from_the_environment_once() {
    use std::sync::atomic::Ordering;
    let env = Env::new();
    let (file, pushes) = renamed_author(&env, false);
    let port = free_port();
    let _server = env.serve(port, &[&file, "--sync", "--sync-interval", "1s"]);
    // This remote keeps the earlier name, as if another replica had pushed it.
    let mut synced_at = std::collections::BTreeSet::new();
    wait_for("four syncs", || {
        let status = get_json(port, "/api/sync-status", "");
        synced_at.extend(status["last_synced_at"].as_str().map(str::to_string));
        synced_at.len() == 4
    });
    assert_eq!(recorded_name(&file, "test@example.com"), "New Name");
    assert_eq!(pushes.load(Ordering::SeqCst), 1);
}

/// Without a saved author, the user config is read for one. If it is invalid,
/// the pull still succeeds, and says that the name isn't protected.
#[test]
fn a_pull_works_if_the_author_cant_be_found() {
    let env = Env::new();
    let (file, _) = renamed_author(&env, false);
    std::fs::write(env.home().join("config.toml"), "[author\n").unwrap();
    let mut cmd = env.command(Path::new(VERSO), &["pull", &file]);
    cmd.env_remove("VERSO_AUTHOR_NAME");
    let out = cmd.env_remove("VERSO_AUTHOR_EMAIL").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("invalid user config"), "{stderr}");
}

#[test]
fn an_unpacked_documents_remote_is_not_synced_with_until_allowed() {
    let env = Env::new();
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "write", &file]);
    let dir = env.tmp.path();
    let (url, pushes) = store_remote(&file);
    set_origin(&env, &file, &url);
    env.ok(&["pack", &file]);
    // On another machine, as this one has used the remote.
    let other = Env::new();
    let there = other.tmp.path();
    std::fs::create_dir(there.join("b")).unwrap();
    std::fs::copy(dir.join("a/plan.verso"), there.join("b/plan.verso")).unwrap();
    let theirs = there.join("b/plan.verso").to_str().unwrap().to_string();
    let unpacked = there.join("b/plan.md").to_str().unwrap().to_string();
    let unpack = |args: &[&str]| {
        let out = other.run(&[&["unpack"], args, &[&theirs]].concat());
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    };

    let err = unpack(&[]);
    assert!(err.contains(&url) && err.contains("daemon allow"), "{err}");
    let err = other.fails(&["daemon", "sync", &unpacked]);
    assert!(err.contains("daemon allow"), "{err}");

    // Once allowed, unpacking it again with the same remote keeps it so.
    other.ok(&["daemon", "allow", &unpacked]);
    assert_eq!(unpack(&["--force"]), "");
    let sync = || other.ok(&["daemon", "sync", &unpacked]);
    assert_eq!(sync(), "Already up to date.\n");

    // The bundle doesn't have the user's own `auto_push = false`.
    let config = there.join("b/.verso.plan/config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{text}\n[sync]\nauto_push = false\n")).unwrap();
    let err = unpack(&["--force"]);
    assert!(err.contains("kept auto_push = false"), "{err}");
    std::fs::write(&unpacked, "# Changed\n").unwrap();
    other.ok(&["commit", "-m", "mine", &unpacked]);
    assert!(sync().contains("auto_push is off"));
    assert_eq!(unpack(&["--force", "--quiet"]), "");
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("auto_push = false"), "{text}");
    assert_eq!(pushes.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Nor does it know that the document is excluded.
    other.ok(&["daemon", "exclude", &unpacked]);
    unpack(&["--force"]);
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("excluded = true"), "{text}");
    let is_excluded = || {
        let out = other.run(&["daemon", "sync", &unpacked]);
        String::from_utf8(out.stderr).unwrap().contains("excluded")
    };
    assert!(is_excluded());
    // Not even after a move, with a config that can't be read.
    std::fs::rename(there.join("b"), there.join("c")).unwrap();
    std::fs::create_dir(there.join("b")).unwrap();
    let moved = |name: &str| there.join("c").join(name).to_str().unwrap().to_string();
    std::fs::write(moved(".verso.plan/config.toml"), "<<<<<<<\n").unwrap();
    let out = other.run(&["unpack", "--force", &moved("plan.verso")]);
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("daemon include"), "{err}");
    let err = other.fails(&["daemon", "sync", &moved("plan.md")]);
    assert!(err.contains("excluded"), "{err}");
    std::fs::remove_dir(there.join("b")).unwrap();
    std::fs::rename(there.join("c"), there.join("b")).unwrap();

    // What the bundle says doesn't undo what the user chose.
    env.ok(&["daemon", "include", &file]);
    env.ok(&["pack", &file]);
    std::fs::copy(dir.join("a/plan.verso"), &theirs).unwrap();
    unpack(&["--force"]);
    assert!(is_excluded());
    remove_dir_all(&there.join("b/.verso.plan"));
    std::fs::remove_file(&unpacked).unwrap();
    unpack(&[]);
    assert!(is_excluded(), "by the index");
    other.ok(&["daemon", "include", &unpacked]);
    env.ok(&["daemon", "exclude", &file]);
    env.ok(&["pack", &file]);
    std::fs::copy(dir.join("a/plan.verso"), &theirs).unwrap();
    unpack(&["--force"]);
    assert!(!is_excluded());
    let left: Vec<_> = std::fs::read_dir(there.join("b"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains("tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// A document in `dir`, the URL of a remote that lacks its last commit, and a
/// count of the pushes that got.
fn ahead_of_remote(env: &Env, dir: &str) -> (String, String, impl Fn() -> usize) {
    let file = env.doc(dir, "plan");
    env.ok(&["commit", "-m", "write", &file]);
    let remote = env.tmp.path().join(format!("{dir}-remote"));
    copy_dir(&env.tmp.path().join(dir), &remote);
    let (url, pushes) = store_remote(remote.join("plan.md").to_str().unwrap());
    std::fs::write(&file, "# Never pushed\n").unwrap();
    env.ok(&["commit", "-m", "more", &file]);
    let pushes = move || pushes.load(std::sync::atomic::Ordering::SeqCst);
    (file, url, pushes)
}

/// A document in `dir` that is the same as its remote, the remote's URL, and a
/// count of the pushes that got.
fn level_with_remote(env: &Env, dir: &str) -> (String, String, impl Fn() -> usize) {
    let file = env.doc(dir, "plan");
    env.ok(&["commit", "-m", "write", &file]);
    let remote = env.tmp.path().join(format!("{dir}-remote"));
    copy_dir(&env.tmp.path().join(dir), &remote);
    let (url, pushes) = store_remote(remote.join("plan.md").to_str().unwrap());
    let pushes = move || pushes.load(std::sync::atomic::Ordering::SeqCst);
    (file, url, pushes)
}

/// Longer than a push that must not happen would take.
fn wait_a_while() {
    std::thread::sleep(Duration::from_millis(1500));
}

#[test]
fn the_daemon_uploads_nothing_before_the_user_agrees() {
    let env = Env::new();
    let (a, a_url, a_pushes) = ahead_of_remote(&env, "a");
    let (b, b_url, b_pushes) = ahead_of_remote(&env, "b");
    set_undecided_origin(&env, &a, &a_url);
    set_undecided_origin(&env, &b, &b_url);

    // There is no terminal to ask in, with `--quiet` or without.
    let start = |args: &[&str]| {
        let out = env.run(args);
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    let says_held = |text: &str| {
        for part in [
            "a/plan.md",
            "b/plan.md",
            &a_url,
            &b_url,
            "verso daemon allow",
        ] {
            assert!(text.contains(part), "no {part} in {text}");
        }
    };
    says_held(&start(&["daemon", "start"]));
    says_held(&env.ok(&["daemon", "status"]));
    std::fs::write(&a, "# Still not\n").unwrap();
    let err = start(&["commit", "-m", "held", &a]);
    assert!(err.contains("not syncing") && err.contains("daemon allow"));
    let out = env.run(&["daemon", "sync", &a]);
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("not uploaded"), "{err}");

    let docs = graphql(env.port(), &env.bearer(), "{ documents { id path } }");
    let docs = docs["documents"].as_array().unwrap();
    let ours = |d: &&Value| d["path"].as_str().unwrap().ends_with("a/plan.md");
    let id = docs.iter().find(ours).unwrap()["id"].as_str().unwrap();
    let page = format!("/d/{id}/api/sync-status");
    assert_eq!(get_json(env.port(), &page, &env.bearer())["state"], "ahead");

    // Stopped before an answer.
    env.ok(&["daemon", "stop"]);
    says_held(&start(&["--quiet", "daemon", "start"]));
    wait_a_while();
    assert_eq!((a_pushes(), b_pushes()), (0, 0));
    let documents = "{ documents { path upload } }";
    let docs = graphql(env.port(), &env.bearer(), documents);
    let docs = docs["documents"].as_array().unwrap();
    assert!(docs.iter().all(|d| d["upload"] == "HELD"), "{docs:?}");

    // Some are allowed and others not, which is remembered.
    env.ok(&["daemon", "allow", &a]);
    wait_for("the push", || a_pushes() > 0);
    env.ok(&["daemon", "keep-local", &b]);
    let status = env.ok(&["daemon", "status"]);
    assert!(!status.contains("verso daemon allow"), "{status}");
    let err = start(&["daemon", "restart"]);
    assert!(!err.contains("verso daemon allow"), "{err}");
    std::fs::write(&b, "# Mine\n").unwrap();
    assert_eq!(start(&["commit", "-m", "mine", &b]), "");
    wait_a_while();
    assert_eq!(b_pushes(), 0);
}

#[test]
fn an_up_to_date_document_from_before_the_upgrade_is_held() {
    let env = Env::new();
    let (file, url, pushes) = level_with_remote(&env, "a");
    set_undecided_origin(&env, &file, &url);
    env.ok(&["pull", &file]);
    // As a verso without background sync left it.
    let db = rusqlite::Connection::open(env.home().join("state.db")).unwrap();
    db.execute_batch("DROP TABLE remotes; PRAGMA user_version = 1;")
        .unwrap();
    drop(db);

    let start = || {
        let out = env.run(&["--quiet", "daemon", "start"]);
        assert!(out.status.success(), "{out:?}");
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains("a/plan.md") && err.contains("daemon allow"));
        assert!(!err.contains("never used from this machine"), "{err}");
    };
    start();
    assert_eq!(env.ok(&["daemon", "sync", &file]), "Already up to date.\n");
    assert!(env.ok(&["daemon", "status"]).contains("daemon allow"));

    std::fs::write(&file, "# Mine\n").unwrap();
    let out = env.run(&["commit", "-m", "mine", &file]);
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("not syncing"), "{err}");
    wait_a_while();
    env.ok(&["daemon", "stop"]);
    start();
    wait_a_while();
    assert_eq!(pushes(), 0);

    env.ok(&["daemon", "allow", &file]);
    wait_for("the push", || pushes() > 0);
}

/// Linked by `remote add`, and then used by hand.
#[test]
fn pulling_and_pushing_by_hand_allow_no_uploads() {
    let env = Env::new();
    let (file, url, pushes) = level_with_remote(&env, "a");
    set_undecided_origin(&env, &file, &url);
    env.ok(&["pull", &file]);
    env.ok(&["comment", &file, "add", "from here"]);
    env.ok(&["push", &file]);
    let by_hand = pushes();
    assert!(by_hand > 0);
    env.ok(&["daemon", "start"]);
    env.ok(&["daemon", "sync", &file]);
    std::fs::write(&file, "# Mine\n").unwrap();
    env.ok(&["commit", "-m", "mine", &file]);
    wait_a_while();
    assert_eq!(pushes(), by_hand);
    let status = env.ok(&["daemon", "status"]);
    assert!(status.contains("daemon allow"), "{status}");
}

/// They use a link only to say which document it is (protocol §3.5).
#[test]
fn pull_and_push_ignore_the_revision_in_a_link() {
    let head = |file: &str| {
        let store = verso_core::store::Store::open_for_file(Path::new(file)).unwrap();
        store.read_head().unwrap().unwrap()
    };
    let author = Env::new();
    let file = author.doc("a", "plan");
    let first = head(&file);
    author.ok(&["commit", "-m", "write", &file]);
    let latest = head(&file);
    assert_ne!(first, latest);
    let (url, pushes) = store_remote(&file);
    let link = format!("{url}/d/abcdefghijkl/plan?rev={first}");

    let env = Env::new();
    let out = env.ok(&["pull", &link]);
    let copy = out.lines().find_map(|l| l.strip_prefix("Downloaded to "));
    let copy = copy.unwrap_or_else(|| panic!("{out}"));
    assert!(Path::new(copy).starts_with(env.tmp.path()), "{out}");
    assert_eq!(head(copy), latest);
    // Now that there is a copy, too.
    assert_eq!(env.ok(&["pull", &link]), "Already up to date.\n");

    env.ok(&["comment", copy, "add", "from here"]);
    let out = env.ok(&["push", copy, &link]);
    assert!(out.contains(&latest[..8]), "{out}");
    assert_eq!(pushes.load(std::sync::atomic::Ordering::SeqCst), 1);
    let remotes = env.ok(&["remote", copy, "list"]);
    assert_eq!(remotes, format!("origin\t{url} (doc: abcdefgh)\n"));
}

#[test]
fn all_waiting_documents_can_be_allowed_without_a_daemon() {
    let env = Env::new();
    let (a, url, pushes) = ahead_of_remote(&env, "a");
    set_undecided_origin(&env, &a, &url);
    let out = env.ok(&["daemon", "allow", "--all"]);
    assert!(out.contains("a/plan.md") && out.contains(&url), "{out}");
    assert!(!env.home().join("daemon.json").exists(), "starts no daemon");
    let out = env.ok(&["daemon", "keep-local", "--all"]);
    assert!(out.contains("no documents"), "{out}");
    let out = env.run(&["daemon", "start"]);
    assert_eq!(String::from_utf8(out.stderr).unwrap(), "");
    wait_for("the push", || pushes() > 0);

    // One whose file is gone isn't decided about.
    let (gone, url, _) = level_with_remote(&env, "b");
    set_undecided_origin(&env, &gone, &url);
    std::fs::remove_file(&gone).unwrap();
    let out = env.ok(&["daemon", "allow", "--all"]);
    assert!(out.contains("no documents"), "{out}");

    let err = env.fails(&["daemon", "allow", &env.doc("c", "local")]);
    assert!(err.contains("no remote"), "{err}");
}

#[test]
fn opening_a_checkout_neither_uploads_nor_contacts_its_remote() {
    let author = Env::new();
    let (file, url, pushes) = ahead_of_remote(&author, "a");
    set_undecided_origin(&author, &file, &url);
    let env = Env::new();
    let checkout = env.tmp.path().join("checkout");
    copy_dir(&author.tmp.path().join("a"), &checkout);
    let before = std::fs::read(checkout.join(".verso.plan/HEAD")).unwrap();
    let out = env.run(&["open", "--no-open", checkout.to_str().unwrap()]);
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(
        err.contains("never used from this machine") && err.contains(&url),
        "{err}"
    );
    wait_a_while();
    assert_eq!(pushes(), 0);
    let log = std::fs::read_to_string(env.home().join("daemon.log")).unwrap();
    assert!(log.contains("not syncing with"), "{log}");
    assert_eq!(
        std::fs::read(checkout.join(".verso.plan/HEAD")).unwrap(),
        before
    );
    let doc = checkout.join("plan.md");
    env.ok(&["daemon", "allow", doc.to_str().unwrap()]);
    wait_for("the push", || pushes() > 0);
}

#[test]
fn a_shared_document_syncs_without_a_question() {
    let env = Env::new();
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "write", &file]);
    let dir = env.tmp.path();
    copy_dir(&dir.join("a"), &dir.join("r"));
    let (url, pushes) = store_remote(dir.join("r/plan.md").to_str().unwrap());
    env.ok(&["share", &file, "--server", &url]);
    std::fs::write(&file, "# More\n").unwrap();
    env.ok(&["commit", "-m", "before the first daemon", &file]);
    let out = env.run(&["daemon", "start"]);
    assert_eq!(String::from_utf8(out.stderr).unwrap(), "");
    wait_for("the push", || {
        pushes.load(std::sync::atomic::Ordering::SeqCst) > 0
    });
}

#[test]
fn a_moved_document_stays_excluded_whatever_its_remote_was_then() {
    for remote_comes_later in [false, true] {
        let env = Env::new();
        let (file, url, pushes) = ahead_of_remote(&env, "a");
        if !remote_comes_later {
            set_origin(&env, &file, "http://127.0.0.1:1");
        }
        env.ok(&["daemon", "exclude", &file]);
        if remote_comes_later {
            set_origin(&env, &file, &url);
        } else {
            // By hand, so only the commit can notice.
            let config = Path::new(&file).with_file_name(".verso.plan/config.toml");
            let text = std::fs::read_to_string(&config).unwrap();
            std::fs::write(&config, text.replace("http://127.0.0.1:1", &url)).unwrap();
            std::fs::write(&file, "# Excluded\n").unwrap();
            env.ok(&["commit", "-m", "excluded", &file]);
        }
        env.ok(&["daemon", "start"]);
        let dir = env.tmp.path();
        std::fs::rename(dir.join("a"), dir.join("moved")).unwrap();
        let moved = dir.join("moved/plan.md");
        std::fs::write(&moved, "# Moved\n").unwrap();
        let moved = moved.to_str().unwrap();
        env.ok(&["commit", "-m", "moved", moved]);
        // Were it not for that, this would upload it.
        env.ok(&["daemon", "allow", moved]);
        wait_a_while();
        assert_eq!(pushes(), 0);
    }
}

#[test]
fn a_forced_unpack_needs_no_index() {
    let env = Env::new();
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "write", &file]);
    env.ok(&["pack", &file]);
    let bundle = Path::new(&file).with_extension("verso");
    let args = ["unpack", "--force", bundle.to_str().unwrap()];
    let config = Path::new(&file).with_file_name(".verso.plan/config.toml");
    let is_excluded = || {
        let config = std::fs::read_to_string(&config).unwrap();
        config.contains("excluded = true")
    };

    let mut homeless = env.command(Path::new(VERSO), &args);
    for name in ["VERSO_HOME", "HOME", "USERPROFILE"] {
        homeless.env_remove(name);
    }
    let out = homeless.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!is_excluded());

    // It could say that the document is excluded.
    for name in ["state.db-wal", "state.db-shm"] {
        let _ = std::fs::remove_file(env.home().join(name));
    }
    std::fs::write(
        env.home().join("state.db"),
        "not a database, but longer\n".repeat(200),
    )
    .unwrap();
    let out = env.run(&args);
    assert!(out.status.success(), "{out:?}");
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("can't tell whether"), "{err}");
    assert!(is_excluded());
}

#[test]
fn a_failed_forced_unpack_changes_nothing() {
    let env = Env::new();
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "write", &file]);
    let (url, _) = store_remote(&file);
    set_origin(&env, &file, &url);
    env.ok(&["pack", &file]);
    let dir = env.tmp.path().join("a");
    let bundle = dir.join("plan.verso");
    let bundle_arg = bundle.to_str().unwrap();
    let good = std::fs::read(&bundle).unwrap();
    let names = || {
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    let before = names();

    // One that can't be read, and one whose store turns out to be bad.
    let mut tar = tar::Builder::new(Vec::new());
    let manifest = br#"{"format":"verso-bundle","format_version":"1.1"}"#;
    for (path, data) in [("manifest.json", &manifest[..]), ("HEAD", b"null\n")] {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, path, data).unwrap();
    }
    let hollow = zstd::encode_all(&tar.into_inner().unwrap()[..], 0).unwrap();
    for bad in [b"not a bundle".to_vec(), hollow] {
        std::fs::write(&bundle, bad).unwrap();
        env.fails(&["unpack", "--force", bundle_arg]);
        assert_eq!(names(), before);
        env.ok(&["validate", &file]);
        // Neither lost nor excluded.
        assert_eq!(env.ok(&["daemon", "sync", &file]), "Already up to date.\n");
    }
    std::fs::write(&bundle, good).unwrap();
    env.ok(&["unpack", "--force", bundle_arg]);
    assert_eq!(env.ok(&["daemon", "sync", &file]), "Already up to date.\n");
}

/// The exclusion is in the document's own config, so it doesn't matter how the
/// document got where it is, or what the index has for that path.
#[test]
fn an_exclusion_belongs_to_the_document_not_to_its_path() {
    // What happens to a document that is at `a`, and where it ends up.
    type Steps = fn(&Env, &Path, &str);
    let cases: [(&str, &str, Steps); 4] = [
        ("excluded without its remote", "a", |env, dir, url| {
            std::fs::rename(dir.join("a"), dir.join("b")).unwrap();
            let moved = dir.join("b/plan.md");
            let moved = moved.to_str().unwrap();
            env.ok(&["remote", moved, "remove", "origin"]);
            env.ok(&["daemon", "exclude", moved]);
            set_undecided_origin(env, moved, url);
            std::fs::rename(dir.join("b"), dir.join("a")).unwrap();
        }),
        ("a copy in place of the original", "a", |env, dir, _| {
            copy_dir(&dir.join("a"), &dir.join("b"));
            let copy = dir.join("b/plan.md");
            env.ok(&["daemon", "exclude", copy.to_str().unwrap()]);
            remove_dir_all(&dir.join("a"));
            std::fs::rename(dir.join("b"), dir.join("a")).unwrap();
        }),
        ("copied back", "a", |env, dir, _| {
            std::fs::rename(dir.join("a"), dir.join("b")).unwrap();
            let moved = dir.join("b/plan.md");
            env.ok(&["daemon", "exclude", moved.to_str().unwrap()]);
            copy_dir(&dir.join("b"), &dir.join("a"));
        }),
        // One path or two, depending on the file system.
        ("another case", "A", |env, dir, _| {
            std::fs::rename(dir.join("a"), dir.join("A")).unwrap();
            let moved = dir.join("A/plan.md");
            env.ok(&["daemon", "exclude", moved.to_str().unwrap()]);
        }),
    ];
    for (case, end, steps) in cases {
        let env = Env::new();
        let (file, url, pushes) = ahead_of_remote(&env, "a");
        // Uploads are allowed, so only the exclusion is in the way.
        set_origin(&env, &file, &url);
        let dir = env.tmp.path();
        steps(&env, dir, &url);
        // No command records that the document is back.
        env.ok(&["daemon", "start"]);
        wait_a_while();
        assert_eq!(pushes(), 0, "{case}");
        let now = dir.join(end).join("plan.md");
        let now = now.to_str().unwrap();
        let err = env.fails(&["daemon", "sync", now]);
        assert!(err.contains("excluded"), "{case}: {err}");
        env.ok(&["daemon", "include", now]);
        wait_for(case, || pushes() > 0);
    }
}

/// Excluding a copy, and deleting it, says nothing about the original.
#[test]
fn only_the_excluded_copy_is_excluded() {
    let env = Env::new();
    let (file, url, pushes) = ahead_of_remote(&env, "a");
    set_origin(&env, &file, &url);
    let dir = env.tmp.path();
    copy_dir(&dir.join("a"), &dir.join("b"));
    let copy = dir.join("b/plan.md");
    env.ok(&["daemon", "exclude", copy.to_str().unwrap()]);
    remove_dir_all(&dir.join("b"));
    env.ok(&["daemon", "start"]);
    wait_for("the push", || pushes() > 0);
}

/// A daemon that watches the document notices an edit of the config by hand.
#[test]
fn an_exclusion_set_by_hand_is_noticed_at_once() {
    let env = Env::new();
    let (file, url, pushes) = ahead_of_remote(&env, "a");
    set_origin(&env, &file, &url);
    env.ok(&["daemon", "start"]);
    wait_for("the push", || pushes() > 0);
    // Only listens: a query, as `daemon status` makes, looks at the config too.
    let query = "subscription { daemonEvents { type document { state } } }";
    let mut events = Events::subscribe(env.port(), &env.bearer(), "daemonEvents", query);
    // The sync's own changes make the daemon look at everything again.
    std::thread::sleep(Duration::from_secs(2));
    let config = Path::new(&file).with_file_name(".verso.plan/config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{text}\n[sync]\nexcluded = true\n")).unwrap();
    let edited = Instant::now();
    events.wait_for("daemonEvents", |e| e["document"]["state"] == "EXCLUDED");
    // Not by the regular check of all documents.
    assert!(edited.elapsed() < Duration::from_secs(10));
}

/// `[daemon] pinned` counts as soon as the file is saved, without a restart.
#[test]
fn a_change_of_the_pinned_documents_in_the_config_is_noticed_at_once() {
    let env = Env::new();
    let file = env.doc("a", "plan");
    env.ok(&["daemon", "start"]);
    // Only listens: a query would look at the config too.
    let query = "subscription { daemonEvents { type document { pinned pinnedByConfig } } }";
    let mut events = Events::subscribe(env.port(), &env.bearer(), "daemonEvents", query);
    // What the start sets off has to be over.
    std::thread::sleep(Duration::from_secs(2));
    let config = env.home().join("config.toml");
    for is_pinned in [true, false] {
        // The second one is as long as the first, and as old.
        let other = file.replace("plan.md", "none.md");
        let pinned = [if is_pinned { &file } else { &other }];
        // As editors save: another file takes its place.
        let new = env.home().join("config.toml.new");
        std::fs::write(&new, format!("[daemon]\npinned = {pinned:?}\n")).unwrap();
        let new_file = std::fs::File::options().write(true).open(&new).unwrap();
        let time = std::time::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        new_file.set_modified(time).unwrap();
        drop(new_file);
        std::fs::rename(&new, &config).unwrap();
        let edited = Instant::now();
        let event = events.wait_for("daemonEvents", |e| {
            e["document"]["pinnedByConfig"] == is_pinned
        });
        assert_eq!(event["document"]["pinned"], false);
        // Not by the regular check of all documents.
        assert!(edited.elapsed() < Duration::from_secs(10));
    }
}

/// Commands after which one may expect background sync say that an archived
/// document isn't synced.
#[test]
fn commands_note_that_a_document_is_archived() {
    let env = Env::new();
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "write", &file]);
    let dir = env.tmp.path();
    copy_dir(&dir.join("a"), &dir.join("r"));
    let (url, _) = store_remote(dir.join("r/plan.md").to_str().unwrap());
    let archive = |on: bool| {
        let db = rusqlite::Connection::open(env.home().join("state.db")).unwrap();
        let changed = db.execute("UPDATE documents SET archived = ?1", [on]);
        assert_eq!(changed.unwrap(), 1);
    };
    let notes = |args: &[&str]| {
        let out = env.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        let err = String::from_utf8(out.stderr).unwrap();
        err.contains("is archived") && err.contains("unarchive it")
    };
    archive(true);
    assert!(notes(&["share", &file, "--server", &url]));
    env.ok(&["pack", &file]);
    let bundle = Path::new(&file).with_extension("verso");
    let unpack = ["unpack", "--force", bundle.to_str().unwrap()];
    let allow = ["daemon", "allow", &file];
    let include = ["daemon", "include", &file];
    for args in [&unpack[..], &allow, &include] {
        assert!(notes(args), "{args:?}");
    }
    assert!(!notes(&["daemon", "exclude", &file]));
    assert!(!notes(&["daemon", "keep-local", &file]));
    archive(false);
    for args in [&unpack[..], &allow, &include] {
        assert!(!notes(args), "{args:?}");
    }
}

/// An older verso kept the exclusion only in the index.
#[test]
fn an_exclusion_in_the_index_still_counts_until_the_document_is_included() {
    let env = Env::new();
    let (file, url, pushes) = ahead_of_remote(&env, "a");
    set_origin(&env, &file, &url);
    let db = rusqlite::Connection::open(env.home().join("state.db")).unwrap();
    db.execute("UPDATE documents SET excluded = 1", ()).unwrap();
    drop(db);
    env.ok(&["daemon", "start"]);
    let err = env.fails(&["daemon", "sync", &file]);
    assert!(err.contains("excluded"), "{err}");
    wait_a_while();
    assert_eq!(pushes(), 0);
    env.ok(&["daemon", "include", &file]);
    wait_for("the push", || pushes() > 0);
}

/// Excluded where it was moved to, a document must not be uploaded again once
/// it is back at a path where it wasn't excluded.
#[test]
fn a_document_stays_excluded_when_it_moves_back() {
    // Where it is before it is excluded, with a commit in each place after the
    // first or not, and where it goes back to.
    for (before, commits, back) in [
        (&["a", "b"][..], false, "a"),
        (&["a", "b", "c"], true, "a"),
        (&["a", "b", "c"], true, "b"),
    ] {
        let env = Env::new();
        let file = env.doc("a", "plan");
        env.ok(&["commit", "-m", "write", &file]);
        // The remote has a copy of its own, as the document doesn't stay in
        // place.
        let dir = env.tmp.path();
        copy_dir(&dir.join("a"), &dir.join("remote"));
        let (url, pushes) = store_remote(dir.join("remote/plan.md").to_str().unwrap());
        set_origin(&env, &file, &url);
        let pushes = || pushes.load(std::sync::atomic::Ordering::SeqCst);
        // Another copy, which stays in place and isn't excluded.
        copy_dir(&dir.join("a"), &dir.join("copy"));
        let copy = dir.join("copy/plan.md");
        let copy = copy.to_str().unwrap();
        env.ok(&["daemon", "allow", copy]);

        let path = |at: &str| dir.join(at).join("plan.md").to_str().unwrap().to_string();
        let commit = |at: &str| {
            std::fs::write(path(at), format!("# At {at}\n")).unwrap();
            env.ok(&["commit", "-m", at, &path(at)]);
        };
        for step in before.windows(2) {
            std::fs::rename(dir.join(step[0]), dir.join(step[1])).unwrap();
            if commits {
                commit(step[1]);
            }
        }
        let last = before[before.len() - 1];
        env.ok(&["daemon", "exclude", &path(last)]);
        env.ok(&["daemon", "start"]);
        std::fs::rename(dir.join(last), dir.join(back)).unwrap();
        std::fs::write(path(back), "# Back\n").unwrap();
        env.ok(&["commit", "-m", "back", &path(back)]);
        wait_a_while();
        assert_eq!(pushes(), 0, "{before:?} to {back}");
        let out = env.ok(&["daemon", "sync", copy]);
        assert!(out.contains("Already up to date"), "{out}");

        // Only the user ends it.
        env.ok(&["daemon", "include", &path(back)]);
        wait_for("the commits are uploaded", || pushes() > 0);
    }
}

/// While another process has the store's lock, excluding must not claim to have
/// worked without knowing which document it is, and a document that is already
/// known opens without waiting.
#[test]
fn a_busy_document_opens_but_is_not_half_excluded() {
    let env = Env::new();
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "write", &file]);
    env.ok(&["daemon", "start"]);
    let lock = Path::new(&file).with_file_name(".verso.plan/lock");
    let lock = std::fs::File::options().write(true).open(lock).unwrap();
    lock.lock().unwrap();

    let args = ["daemon", "exclude", &file];
    let mut exclude = env.command(Path::new(VERSO), &args);
    let out = exclude.env("VERSO_LOCK_TIMEOUT", "1").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");

    let started = Instant::now();
    env.ok(&["open", "--no-open", &file]);
    assert!(started.elapsed() < Duration::from_secs(8));

    drop(lock);
    env.ok(&args);
}

#[test]
fn a_moved_document_stays_excluded() {
    let env = Env::new();
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "write", &file]);
    // The remote has a copy of its own, as the document doesn't stay in place.
    let remote = env.tmp.path().join("remote");
    let update_remote = |from: &str| {
        let _ = std::fs::remove_dir_all(&remote);
        copy_dir(&env.tmp.path().join(from), &remote);
    };
    update_remote("a");
    let (url, pushes) = store_remote(remote.join("plan.md").to_str().unwrap());
    set_origin(&env, &file, &url);
    env.ok(&["daemon", "exclude", &file]);
    env.ok(&["daemon", "start"]);
    let dir = env.tmp.path();
    let mv = |from: &str, to: &str| {
        std::fs::create_dir_all(dir.join(to)).unwrap();
        for name in ["plan.md", ".verso.plan"] {
            std::fs::rename(dir.join(from).join(name), dir.join(to).join(name)).unwrap();
        }
        dir.join(to).join("plan.md").to_str().unwrap().to_string()
    };
    let commit = |file: &str, text: &str| {
        std::fs::write(file, format!("# Title of plan\n\n{text}\n")).unwrap();
        let out = env.run(&["commit", "-m", text, file]);
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    };

    let moved = mv("a", "b");
    assert_eq!(commit(&moved, "Private"), "");
    let err = env.fails(&["daemon", "sync", &moved]);
    assert!(err.contains("excluded"), "{err}");
    // With nothing new to push, as this remote doesn't take that.
    update_remote("b");
    let err = String::from_utf8(env.run(&["share", &moved]).stderr).unwrap();
    assert!(err.contains("daemon include"), "{err}");
    let before = pushes.load(std::sync::atomic::Ordering::SeqCst);

    // Including it there is what counts at the next move.
    let again = mv("b", "c");
    assert_eq!(commit(&again, "Still private"), "");
    env.ok(&["daemon", "include", &again]);
    let last = mv("c", "d");
    assert_eq!(commit(&last, "Shared"), "syncing to origin\n");
    wait_for("the push", || {
        pushes.load(std::sync::atomic::Ordering::SeqCst) > before
    });
}

/// A bundle can need both `include` and `allow` before it syncs.
#[test]
fn unpacking_an_excluded_document_with_an_unknown_remote_names_both() {
    let (env, other) = (Env::new(), Env::new());
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "one", &file]);
    set_origin(&env, &file, "http://127.0.0.1:9");
    env.ok(&["daemon", "exclude", &file]);
    env.ok(&["pack", &file]);
    let bundle = other.tmp.path().join("plan.verso");
    std::fs::copy(Path::new(&file).with_extension("verso"), &bundle).unwrap();
    let out = other.run(&["unpack", bundle.to_str().unwrap()]);
    assert!(out.status.success());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("daemon include"), "{err}");
    assert!(err.contains("daemon allow"), "{err}");
}

/// The config holds what the user chose, so a bundle without one must not
/// replace a store that has it.
#[test]
fn a_bundle_without_a_config_replaces_nothing() {
    let env = Env::new();
    let file = env.doc("a", "plan");
    env.ok(&["commit", "-m", "one", &file]);
    env.ok(&["pack", &file]);
    env.ok(&["daemon", "exclude", &file]);
    let bundle = Path::new(&file).with_extension("verso");

    let whole = zstd::decode_all(std::fs::File::open(&bundle).unwrap()).unwrap();
    // The second would leave the store without a config where case matters.
    for renamed in [None, Some("CONFIG.TOML")] {
        let mut changed = tar::Builder::new(Vec::new());
        let mut configs = 0;
        for entry in tar::Archive::new(&whole[..]).entries().unwrap() {
            let mut entry = entry.unwrap();
            let mut path = entry.path().unwrap().into_owned();
            if path.ends_with("config.toml") {
                configs += 1;
                match renamed {
                    Some(name) => path = name.into(),
                    None => continue,
                }
            }
            let mut header = entry.header().clone();
            changed.append_data(&mut header, path, &mut entry).unwrap();
        }
        assert_eq!(configs, 1);
        let packed = zstd::encode_all(&changed.into_inner().unwrap()[..], 3).unwrap();
        std::fs::write(&bundle, packed).unwrap();

        let err = env.fails(&["unpack", "--force", bundle.to_str().unwrap()]);
        assert!(err.contains("it has no config.toml"), "{renamed:?}: {err}");
    }
    let config = Path::new(&file).with_file_name(".verso.plan/config.toml");
    let text = std::fs::read_to_string(config).unwrap();
    assert!(text.contains("excluded = true"), "{text}");
}
