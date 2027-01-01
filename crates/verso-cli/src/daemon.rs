//! The local daemon: one background server on `127.0.0.1:3773` for every
//! verso document the user opens, and the `verso open` / `verso daemon`
//! commands that control it.
//!
//! State lives in `VERSO_HOME` (default `~/.verso/`):
//!
//! - `daemon.lock`: exclusively locked for as long as a daemon process lives.
//!   This, not the files below, says whether a daemon is running.
//! - `daemon.json`: [`DaemonInfo`], written once the daemon is listening.
//! - `daemon.token`: the Bearer token, which every route but `/health` and
//!   `/auth` needs, or a browser session made from it (see [`crate::guard`]).
//!   Kept across restarts; only `verso daemon restart` replaces it.
//! - `daemon.log`: output of the detached process.

use anyhow::{bail, Context, Result};
use axum::{
    extract::{Query, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Json, Response},
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::future::IntoFuture;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use verso_core::store::Store;

use crate::catalog::{Catalog, HeldDocument};
use crate::cli;
use crate::consent;
use crate::coordinator::{Coordinator, Timing};
use crate::graphql;
use crate::guard::{self, Guard, ServerKind, Sessions};
use crate::home;
use crate::index;
use crate::serve::{self, DocRegistry, RegisteredDoc};
use crate::sync::{describe_discarded, DiscardedText, SyncTarget};

const DEFAULT_PORT: u16 = 3773;
const PORT_ENV: &str = "VERSO_DAEMON_PORT";
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long a daemon holding the lock may take to answer its control API.
const RESPOND_TIMEOUT: Duration = Duration::from_secs(10);
/// How long `verso daemon sync` waits: the daemon talks to a remote server,
/// which may be slow, and may send it a large document.
const SYNC_TIMEOUT: Duration = Duration::from_secs(600);
/// How long one probe of the control API may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long to wait after each way of asking the daemon to exit. Longer than
/// [`DRAIN_TIMEOUT`], so a clean shutdown isn't cut short.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a stopping daemon waits for requests in progress.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How long to wait for a daemon to respond, or to exit when asked: `normal`,
/// unless a test shortens it with `VERSO_TEST_DAEMON_WAIT_MS`. Release builds
/// don't read that.
fn wait_limit(normal: Duration) -> Duration {
    if !cfg!(debug_assertions) {
        return normal;
    }
    std::env::var("VERSO_TEST_DAEMON_WAIT_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map_or(normal, Duration::from_millis)
}

/// The log is started over past this size, when a daemon starts.
const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// `daemon.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DaemonInfo {
    pid: u32,
    port: u16,
    version: String,
    build_id: String,
    started_at: String,
    /// Started with `verso daemon run` in someone's terminal, so `verso open`
    /// must not replace it with a background one.
    #[serde(default)]
    foreground: bool,
    /// The executable the daemon runs, resolved.
    #[serde(default)]
    exe: Option<String>,
    /// Syncs documents by itself. False in builds from before that.
    #[serde(default)]
    background_sync: bool,
}

impl DaemonInfo {
    fn is_this_build(&self) -> bool {
        self.version == VERSION && self.build_id == build_id()
    }

    /// Whether `verso open` should replace this daemon, from another build,
    /// with one of this build: when it is an older version, or another build
    /// of this same executable (rebuilt or reinstalled in place). Any other
    /// build is left alone, so two copies of verso, an installed one and a
    /// worktree's, don't keep replacing each other's daemon.
    fn is_outdated(&self) -> bool {
        if self.is_this_build() {
            return false;
        }
        let older = match (parse_version(&self.version), parse_version(VERSION)) {
            (Some(running), Some(ours)) => running < ours,
            _ => false,
        };
        older || (self.exe.is_some() && self.exe == current_exe())
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

/// `GET /daemon/status`.
#[derive(Debug, Serialize, Deserialize)]
struct DaemonStatus {
    uptime_seconds: u64,
    /// Documents kept in sync as they change: the Active ones.
    active_syncs: usize,
    documents: Vec<RegisteredDoc>,
    /// Documents that aren't uploaded until the user allows it.
    #[serde(default)]
    held: Vec<HeldDocument>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RegisterRequest {
    /// Absolute paths of `.md` files.
    paths: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RegisterResponse {
    documents: Vec<RegisteredDoc>,
}

/// `POST /daemon/nonce`.
#[derive(Debug, Serialize, Deserialize)]
struct NonceResponse {
    /// For one `GET /auth`.
    nonce: String,
}

/// Identifies the build of the running binary: rebuilding or reinstalling
/// changes it even when the version stays the same. Taken from the
/// executable's size and modification time, which is cheap enough for every
/// `verso open`.
fn build_id() -> String {
    let stamp = std::env::current_exe()
        .and_then(std::fs::metadata)
        .ok()
        .map(|m| {
            let modified = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            format!("{}:{modified}", m.len())
        })
        .unwrap_or_default();
    hex::encode(Sha256::digest(stamp))[..12].to_string()
}

/// `1.2.3` as numbers, ignoring any pre-release or build suffix.
fn parse_version(version: &str) -> Option<Vec<u64>> {
    let core = version.split(['-', '+']).next()?;
    core.split('.').map(|n| n.parse().ok()).collect()
}

/// This process's executable, symlinks resolved, as a string.
fn current_exe() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    exe.into_os_string().into_string().ok()
}

/// The port to start a daemon on: `--port`, else `VERSO_DAEMON_PORT`, else
/// `fallback`.
fn resolve_port(flag: Option<u16>, fallback: u16) -> Result<u16> {
    let port = match (flag, std::env::var(PORT_ENV)) {
        (Some(port), _) => port,
        (None, Ok(v)) if !v.is_empty() => v
            .parse()
            .with_context(|| format!("invalid {PORT_ENV}: {v:?}"))?,
        _ => fallback,
    };
    let home_is_set = std::env::var_os("VERSO_HOME").is_some_and(|v| !v.is_empty());
    check_port_allowed(port, home_is_set)?;
    Ok(port)
}

fn check_port_allowed(port: u16, verso_home_is_set: bool) -> Result<()> {
    if port != DEFAULT_PORT && !verso_home_is_set {
        bail!(
            "a daemon on a port other than {DEFAULT_PORT} needs its own state directory\n  \
             hint: set VERSO_HOME, e.g. `VERSO_HOME=$(mktemp -d) verso daemon run --foreground --port {port}`"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// What holds a port
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PortHolder {
    /// Nothing is listening.
    Free,
    /// `verso serve`.
    Serve,
    /// A verso daemon.
    Daemon,
    /// Anything else, including a `verso serve` from before `/health`.
    Other,
}

/// Identify what is listening on a local port, by its `GET /health`.
pub(crate) async fn probe_port(port: u16) -> PortHolder {
    if tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .is_err()
    {
        return PortHolder::Free;
    }
    let Ok(client) = local_client() else {
        return PortHolder::Other;
    };
    let health = async {
        let resp = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .timeout(PROBE_TIMEOUT)
            .send()
            .await?;
        resp.json::<serde_json::Value>().await
    };
    match health.await.ok().as_ref().and_then(|h| h["kind"].as_str()) {
        Some("serve") => PortHolder::Serve,
        Some("daemon") => PortHolder::Daemon,
        _ => PortHolder::Other,
    }
}

/// Why a daemon can't start on `port`, and what to do about it.
fn port_taken_message(port: u16, holder: PortHolder) -> String {
    match holder {
        PortHolder::Serve => format!(
            "`verso serve` is running on port {port}, which the verso daemon needs\n  \
             hint: stop that `verso serve`, or restart it on another port with `verso serve --port <port>`"
        ),
        PortHolder::Daemon => format!(
            "a verso daemon with a different VERSO_HOME is running on port {port}\n  \
             hint: stop it with `verso daemon stop` under that VERSO_HOME, or set {PORT_ENV}"
        ),
        PortHolder::Free | PortHolder::Other => format!(
            "port {port}, which the verso daemon needs, is in use by another process \
             (perhaps an older `verso serve`)\n  hint: stop that process and try again"
        ),
    }
}

/// An HTTP client for servers on this machine: never through a proxy.
fn local_client() -> Result<reqwest::Client> {
    // As in `http_client` in cli.rs: reqwest needs a provider to build.
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("failed to initialize HTTP client")
}

// ---------------------------------------------------------------------------
// Finding, starting and stopping the daemon
// ---------------------------------------------------------------------------

/// The daemon's files in `VERSO_HOME`.
struct DaemonHome(PathBuf);

/// A daemon that answered its control API.
struct Running {
    info: DaemonInfo,
    token: String,
    client: reqwest::Client,
}

enum Found {
    Stopped,
    Running(Running),
    /// A process holds `daemon.lock` but doesn't answer.
    Unresponsive(Option<DaemonInfo>),
}

impl DaemonHome {
    fn locate() -> Result<Self> {
        let dir = home::verso_home_dir().context("no home directory (set HOME or VERSO_HOME)")?;
        Ok(DaemonHome(std::path::absolute(dir)?))
    }

    fn lock_path(&self) -> PathBuf {
        self.0.join("daemon.lock")
    }

    fn info_path(&self) -> PathBuf {
        self.0.join("daemon.json")
    }

    fn token_path(&self) -> PathBuf {
        self.0.join("daemon.token")
    }

    fn log_path(&self) -> PathBuf {
        self.0.join("daemon.log")
    }

    /// Whether a daemon process is alive. A daemon that is starting retries
    /// its lock, so the moment this holds a shared one doesn't stop it.
    fn is_locked(&self) -> Result<bool> {
        let path = self.lock_path();
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e).with_context(|| format!("failed to open {}", path.display())),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("failed to check {}", path.display()))
            }
        }
    }

    /// Become the daemon for this directory. The lock lasts as long as the
    /// returned file stays open.
    ///
    /// Retries only while other commands' checks ([`Self::is_locked`]) are in
    /// the way. With another daemon running this fails at once: waiting would
    /// let a start that lost the race take over when that daemon is stopped.
    async fn acquire_lock(&self) -> Result<std::fs::File> {
        let path = self.lock_path();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::WouldBlock)
                    if !self.is_locked()? && Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(std::fs::TryLockError::WouldBlock) => bail!(already_running(self.read_info())),
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(e).with_context(|| format!("failed to lock {}", path.display()))
                }
            }
        }
    }

    fn read_info(&self) -> Option<DaemonInfo> {
        serde_json::from_slice(&std::fs::read(self.info_path()).ok()?).ok()
    }

    /// The saved token, if there is a well-formed one.
    fn read_token(&self) -> Option<String> {
        let token = std::fs::read_to_string(self.token_path()).ok()?;
        let token = token.trim();
        (token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| token.to_string())
    }

    /// The token to run with: the saved one unless `rotate`, or a new one.
    /// Call with the daemon lock held.
    fn prepare_token(&self, rotate: bool) -> Result<String> {
        if let Some(token) = self.read_token().filter(|_| !rotate) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(self.token_path(), std::fs::Permissions::from_mode(0o600))
                    .context("failed to restrict permissions of daemon.token")?;
            }
            return Ok(token);
        }
        let token = guard::random_secret()?;
        self.write_private(&self.token_path(), token.as_bytes())?;
        Ok(token)
    }

    /// Atomically write a file only the user can read (tempfile creates them
    /// with mode 0600; on Windows the profile directory's ACL applies).
    fn write_private(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let write = || -> Result<()> {
            let mut tmp = tempfile::NamedTempFile::new_in(&self.0)?;
            tmp.write_all(bytes)?;
            tmp.persist(path)?;
            Ok(())
        };
        write().with_context(|| format!("failed to write {}", path.display()))
    }

    /// Look for this directory's daemon, giving one that is still starting
    /// (or finishing) time to do so.
    async fn find(&self) -> Result<Found> {
        let client = local_client()?;
        let deadline = Instant::now() + wait_limit(RESPOND_TIMEOUT);
        while self.is_locked()? {
            if let Some(running) = self.connect(&client).await {
                return Ok(Found::Running(running));
            }
            if Instant::now() >= deadline {
                return Ok(Found::Unresponsive(self.read_info()));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        Ok(Found::Stopped)
    }

    async fn connect(&self, client: &reqwest::Client) -> Option<Running> {
        let running = Running {
            info: self.read_info()?,
            token: self.read_token()?,
            client: client.clone(),
        };
        let probe = running.send(reqwest::Method::GET, "/daemon/ping", None);
        tokio::time::timeout(PROBE_TIMEOUT, probe)
            .await
            .ok()?
            .ok()?;
        Some(running)
    }

    /// Start a detached daemon and wait until it answers.
    async fn start(&self, port: u16, rotate_token: bool) -> Result<Running> {
        home::create_state_dir(&self.0)
            .with_context(|| format!("failed to create {}", self.0.display()))?;
        if port != 0 {
            let holder = probe_port(port).await;
            if holder != PortHolder::Free {
                // Another command may have started ours since the caller looked.
                if let Found::Running(running) = self.find().await? {
                    return Ok(running);
                }
                bail!(port_taken_message(port, holder));
            }
        }

        let (log, log_start) = self.open_log()?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["daemon", "run", "--detached", "--port", &port.to_string()])
            .current_dir(&self.0)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        if rotate_token {
            command.arg("--rotate-token");
        }
        if std::env::var_os("VERSO_HOME").is_some_and(|v| !v.is_empty()) {
            // It may be relative, and the daemon runs in another directory.
            command.env("VERSO_HOME", &self.0);
        }
        detach(&mut command);
        let mut child = command
            .spawn()
            .context("failed to start the verso daemon")?;

        let client = local_client()?;
        let deadline = Instant::now() + RESPOND_TIMEOUT;
        loop {
            // Check the child first: if it lost to a daemon another command
            // started, that one holds the lock by now.
            let exited = child.try_wait()?.is_some();
            if self.is_locked()? {
                if let Some(running) = self.connect(&client).await {
                    // If another command's daemon won, ours may not have tried
                    // the lock yet. Don't leave it to take over later.
                    if running.info.pid != child.id() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    return Ok(running);
                }
            } else if exited {
                bail!(
                    "the verso daemon failed to start\n{}\n  log: {}",
                    self.log_since(log_start),
                    self.log_path().display()
                );
            }
            if Instant::now() >= deadline {
                bail!(
                    "the verso daemon started but isn't responding\n  log: {}",
                    self.log_path().display()
                );
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// The log for a new daemon to append to, and its current length.
    fn open_log(&self) -> Result<(std::fs::File, u64)> {
        let path = self.log_path();
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let open = || -> std::io::Result<(std::fs::File, u64)> {
            let file = options.open(&path)?;
            let mut len = file.metadata()?.len();
            if len > MAX_LOG_BYTES {
                file.set_len(0)?;
                len = 0;
            }
            Ok((file, len))
        };
        open().with_context(|| format!("failed to open {}", path.display()))
    }

    fn log_since(&self, start: u64) -> String {
        let bytes = std::fs::read(self.log_path()).unwrap_or_default();
        let new = bytes.get(start as usize..).unwrap_or_default();
        String::from_utf8_lossy(new).trim().to_string()
    }

    /// Stop a running daemon: ask it, then terminate it.
    async fn stop(&self, info: &DaemonInfo, running: Option<&Running>) -> Result<()> {
        if let Some(running) = running {
            let path = format!("/daemon/shutdown?pid={}", info.pid);
            let asked = running.send(reqwest::Method::POST, &path, None).await;
            if asked.is_ok() && self.wait_gone(info, STOP_TIMEOUT).await? {
                return Ok(());
            }
        }
        for force in [false, true] {
            // `info` names a live daemon only while it is the current one; a
            // PID of one that exited may belong to another process by now.
            if self.is_gone(info)? {
                return Ok(());
            }
            // It may still have exited since, and its PID been reused.
            if !is_verso_daemon(info.pid) {
                if self.wait_gone(info, STOP_TIMEOUT).await? {
                    return Ok(());
                }
                bail!(
                    "could not stop the verso daemon: process {} isn't one",
                    info.pid
                );
            }
            terminate(info.pid, force);
            // Only the polite attempt is shortened in tests: a kill always
            // works, but a busy machine may take a while to carry it out.
            let limit = if force {
                STOP_TIMEOUT
            } else {
                wait_limit(STOP_TIMEOUT)
            };
            if self.wait_gone(info, limit).await? {
                return Ok(());
            }
        }
        bail!("could not stop the verso daemon (pid {})", info.pid)
    }

    fn is_gone(&self, info: &DaemonInfo) -> Result<bool> {
        // Another command may already have started a new one.
        Ok(!self.is_locked()? || self.read_info().is_some_and(|now| now != *info))
    }

    async fn wait_gone(&self, info: &DaemonInfo, limit: Duration) -> Result<bool> {
        let deadline = Instant::now() + limit;
        while !self.is_gone(info)? {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        Ok(true)
    }

    /// Stop whatever [`Self::find`] found. Returns its info, or `None` if
    /// nothing was running.
    async fn stop_found(&self, found: Found) -> Result<Option<DaemonInfo>> {
        match found {
            Found::Stopped => Ok(None),
            Found::Running(running) => {
                self.stop(&running.info, Some(&running)).await?;
                Ok(Some(running.info))
            }
            Found::Unresponsive(Some(info)) => {
                self.stop(&info, None).await?;
                Ok(Some(info))
            }
            Found::Unresponsive(None) => bail!(self.unresponsive_message(None)),
        }
    }

    fn unresponsive_message(&self, info: Option<&DaemonInfo>) -> String {
        match info {
            Some(info) => format!(
                "the verso daemon (pid {}) is running but not responding\n  \
                 hint: run `verso daemon restart`; its log is {}",
                info.pid,
                self.log_path().display()
            ),
            None => format!(
                "a process holds {} but isn't responding as a verso daemon\n  \
                 hint: stop that process; the daemon's log is {}",
                self.lock_path().display(),
                self.log_path().display()
            ),
        }
    }

    /// The daemon, or an error saying it isn't running.
    async fn expect_running(&self) -> Result<Running> {
        match self.find().await? {
            Found::Running(running) => Ok(running),
            Found::Stopped => bail!(
                "the verso daemon is not running\n  hint: start it with `verso open` or `verso daemon start`"
            ),
            Found::Unresponsive(info) => bail!(self.unresponsive_message(info.as_ref())),
        }
    }

    /// The daemon, started if there is none and restarted if it is from
    /// another build of verso. An automatic restart keeps the token, so open
    /// browser tabs reconnect. Also returns whether it was started just now.
    async fn ensure_running(&self, quiet: bool) -> Result<(Running, bool)> {
        match self.find().await? {
            Found::Stopped => {
                let running = self.start(resolve_port(None, DEFAULT_PORT)?, false).await?;
                if !quiet {
                    eprintln!("started the verso daemon (pid {})", running.info.pid);
                }
                Ok((running, true))
            }
            Found::Running(running) if running.info.is_this_build() => Ok((running, false)),
            Found::Running(running) if running.info.foreground || !running.info.is_outdated() => {
                if !quiet {
                    eprintln!("warning: {}", other_build_message(&running.info));
                }
                Ok((running, false))
            }
            Found::Running(running) => {
                // Checked before stopping anything.
                let port = resolve_port(None, running.info.port)?;
                check_new_port(port, &running.info).await?;
                if !quiet {
                    eprintln!(
                        "restarting the verso daemon: it was started by an older build ({} {})",
                        running.info.version, running.info.build_id
                    );
                }
                self.stop(&running.info, Some(&running)).await?;
                Ok((self.start(port, false).await?, true))
            }
            Found::Unresponsive(info) => bail!(self.unresponsive_message(info.as_ref())),
        }
    }
}

/// Why a daemon from another build is being kept, and how to replace it.
fn other_build_message(info: &DaemonInfo) -> String {
    let how = if info.foreground {
        "restart its `verso daemon run` to switch"
    } else {
        "run `verso daemon restart` with this verso to switch"
    };
    format!(
        "the verso daemon (pid {}) is a different build ({} {}, {}); {how}",
        info.pid,
        info.version,
        info.build_id,
        info.exe.as_deref().unwrap_or("unknown executable"),
    )
}

fn already_running(info: Option<DaemonInfo>) -> String {
    match info {
        Some(info) => format!(
            "the verso daemon is already running (pid {}, port {})",
            info.pid, info.port
        ),
        None => "the verso daemon is already running".to_string(),
    }
}

/// Before replacing `old` with a daemon on another `port`: fail if that port
/// is taken, rather than finding out once `old` is stopped.
async fn check_new_port(port: u16, old: &DaemonInfo) -> Result<()> {
    if port == 0 || port == old.port {
        return Ok(());
    }
    match probe_port(port).await {
        PortHolder::Free => Ok(()),
        holder => bail!(port_taken_message(port, holder)),
    }
}

/// Keep `command` running after this process and its terminal are gone.
fn detach(command: &mut Command) {
    #[cfg(unix)]
    {
        // Out of the terminal's foreground group, so Ctrl+C doesn't reach it.
        // `run` ignores the SIGHUP of a closing terminal.
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
}

/// Whether process `pid` is a verso daemon, going by its command line. Checked
/// before signalling it, as a PID can be reused once its process exits.
fn is_verso_daemon(pid: u32) -> bool {
    let pid = pid.to_string();
    let output = if cfg!(windows) {
        Command::new("tasklist")
            .args(["/FO", "CSV", "/NH", "/FI", &format!("PID eq {pid}")])
            .output()
    } else {
        // -ww: the whole command line, whatever COLUMNS says.
        Command::new("ps")
            .args(["-ww", "-o", "command=", "-p", &pid])
            .output()
    };
    let Ok(output) = output else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    if cfg!(windows) {
        // tasklist shows only the image name.
        text.to_ascii_lowercase().contains("verso")
    } else {
        text.contains("verso") && text.contains("daemon run")
    }
}

/// Terminate a process through the OS. The caller checks whether it worked.
///
/// On Windows both rounds are forceful (`taskkill /F`): a detached daemon has
/// no console to send Ctrl+C to. Its graceful path is `/daemon/shutdown`,
/// which [`DaemonHome::stop`] tries first.
fn terminate(pid: u32, force: bool) {
    let pid = pid.to_string();
    let mut command;
    if cfg!(windows) {
        command = Command::new("taskkill");
        command.args(["/F", "/PID", &pid]);
    } else {
        command = Command::new("kill");
        command.args([if force { "-KILL" } else { "-TERM" }, &pid]);
    }
    let _ = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

impl Running {
    /// Call the control API. A response other than success is an error, with
    /// the server's message when it sent one.
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&RegisterRequest>,
    ) -> Result<reqwest::Response> {
        let response = self.request(method, path, body).await?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        match body["error"].as_str() {
            Some(message) => bail!("{message}"),
            None => bail!("the verso daemon answered {path} with {status}"),
        }
    }

    /// Call the control API, returning whatever it answers.
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&RegisterRequest>,
    ) -> Result<reqwest::Response> {
        let mut request = self
            .client
            .request(method, self.info.url(path))
            .bearer_auth(&self.token)
            .timeout(RESPOND_TIMEOUT);
        if let Some(body) = body {
            request = request.json(body);
        }
        request
            .send()
            .await
            .context("failed to reach the verso daemon")
    }

    async fn status(&self) -> Result<DaemonStatus> {
        let response = self.send(reqwest::Method::GET, "/daemon/status", None);
        response.await?.json().await.context(
            "unexpected response from the verso daemon (a different build?); run `verso daemon restart`",
        )
    }

    /// Run a GraphQL operation on the daemon, and return its `data`. Fails
    /// with the first error it reports.
    async fn graphql(
        &self,
        query: &str,
        variables: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        let body = serde_json::json!({ "query": query, "variables": variables });
        let response = self
            .client
            .post(self.info.url("/graphql"))
            .bearer_auth(&self.token)
            .timeout(timeout)
            .json(&body)
            .send()
            .await
            .context("failed to reach the verso daemon")?;
        let status = response.status();
        let body: serde_json::Value = response
            .json()
            .await
            .with_context(|| format!("unexpected response from the verso daemon ({status})"))?;
        if let Some(message) = body["errors"][0]["message"].as_str() {
            bail!("{message}");
        }
        if !status.is_success() {
            bail!("the verso daemon answered /graphql with {status}");
        }
        Ok(body["data"].clone())
    }

    /// A link that signs a browser in, once, and goes to `page`.
    async fn sign_in_url(&self, page: &str) -> Result<String> {
        let path = "/daemon/nonce";
        let response = self.request(reqwest::Method::POST, path, None).await?;
        // A daemon from an older build, which `verso open` may keep using,
        // has no sessions: the page needs no signing in.
        if matches!(response.status().as_u16(), 404 | 405) {
            return Ok(self.info.url(page));
        }
        let NonceResponse { nonce } = response
            .error_for_status()
            .context("the verso daemon refused to sign a browser in")?
            .json()
            .await
            .context("unexpected response from the verso daemon")?;
        Ok(self.info.url(&format!("/auth?nonce={nonce}&next={page}")))
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// `verso open [path]`.
pub async fn open(path: Option<PathBuf>, no_open: bool, quiet: bool) -> Result<()> {
    // Before starting anything: a bad path needs no daemon.
    let paths = path.as_deref().map(docs_at).transpose()?;

    let (running, is_new) = DaemonHome::locate()?.ensure_running(quiet).await?;
    let mut opened = Vec::new();
    let page = match paths {
        None => "/".to_string(),
        Some(paths) => {
            let response: RegisterResponse = running
                .send(
                    reqwest::Method::POST,
                    "/daemon/register",
                    Some(&RegisterRequest { paths }),
                )
                .await?
                .json()
                .await
                .context("unexpected response from the verso daemon")?;
            opened.extend(response.documents.iter().map(|d| d.path.clone()));
            match response.documents.as_slice() {
                [doc] => format!("/d/{}", doc.local_id),
                _ => "/home".to_string(),
            }
        }
    };

    if !(no_open && quiet) {
        // The browser may not have a session yet, or have one from an old
        // token.
        let sign_in_url = running.sign_in_url(&page).await?;
        if no_open {
            println!("{sign_in_url}");
        } else {
            if !quiet {
                println!("{}", running.info.url(&page));
            }
            if open::that(&sign_in_url).is_err() {
                eprintln!("warning: couldn't open a browser; visit {sign_in_url}");
            }
        }
    }
    // Last, as the page doesn't have to wait for it.
    if is_new {
        settle_held(&running, false).await;
    } else if let Ok(status) = running.status().await {
        let mut held = status.held;
        held.retain(|d| opened.contains(&d.path));
        note_held(&held, false);
    }
    Ok(())
}

/// Show the documents that wait for the user to allow uploads, and if
/// `can_ask`, ask. A daemon that runs is worth more than an answer, so a
/// problem is only a warning.
async fn settle_held(running: &Running, can_ask: bool) {
    let settle = async {
        let held = running.status().await?.held;
        if held.is_empty() || !can_ask {
            note_held(&held, false);
            return Ok(());
        }
        let mut input = std::io::stdin().lock();
        let decided = ask_about_held(&held, &mut input, &mut std::io::stderr())?;
        for may_upload in [true, false] {
            let remotes: Vec<_> = held
                .iter()
                .zip(&decided)
                .filter(|(_, d)| **d == Some(may_upload))
                .map(|(doc, _)| (doc.remote_url.as_str(), doc.doc_id.as_str()))
                .collect();
            consent::decide(&remotes, may_upload)?;
        }
        let waiting = held.into_iter().zip(decided).filter(|(_, d)| d.is_none());
        note_held(&waiting.map(|(doc, _)| doc).collect::<Vec<_>>(), true);
        anyhow::Ok(())
    };
    if let Err(e) = settle.await {
        eprintln!("warning: could not settle which documents may be uploaded: {e:#}");
    }
}

/// How many documents to list where nobody asked for the list.
const LIST_LIMIT: usize = 10;

/// Say on stderr, also with `--quiet`, which documents aren't uploaded, or only
/// how many if there are many or the user `has_seen` them just now.
fn note_held(held: &[HeldDocument], has_seen: bool) {
    if !held.is_empty() {
        eprint!("{}", held_note(held, has_seen));
    }
}

fn held_note(held: &[HeldDocument], has_seen: bool) -> String {
    let is_listed = !has_seen && held.len() <= LIST_LIMIT;
    let mut note = format!(
        "note: nothing is uploaded from {} document(s) until you allow it{}\n",
        held.len(),
        if is_listed { ":" } else { "" }
    );
    if is_listed {
        for doc in held {
            note += &format!("  {}\n", describe_held(doc));
        }
    } else {
        note += "  `verso daemon status` lists them\n";
    }
    note + &format!("  hint: {ALLOW_HINT}\n")
}

const ALLOW_HINT: &str =
    "run `verso daemon allow --all` to upload them, or `verso daemon keep-local --all` not to; \
     for single documents, give their files instead of `--all`";

fn describe_held(doc: &HeldDocument) -> String {
    let url = serve::redact_url_userinfo(&doc.remote_url);
    let url: String = url.chars().filter(|c| !c.is_control()).collect();
    let note = match doc.is_known_remote {
        false => " (never used from this machine, so not contacted either)",
        true => "",
    };
    format!("{} -> {url}{note}", doc.path.escape_debug())
}

/// Ask what to do with each of `held`: `Some` is whether it may be uploaded,
/// `None` not to decide now. Only a clear answer counts as one. The list can
/// be long, so all that is needed to answer comes after it. An answer is about
/// the document on the server, so copies of it are asked about together.
fn ask_about_held(
    held: &[HeldDocument],
    input: &mut dyn std::io::BufRead,
    output: &mut dyn Write,
) -> Result<Vec<Option<bool>>> {
    let ask = |output: &mut dyn Write, input: &mut dyn std::io::BufRead, question: &str| {
        write!(output, "{question} ")?;
        output.flush()?;
        let mut answer = String::new();
        input.read_line(&mut answer)?;
        anyhow::Ok(answer.trim().to_ascii_lowercase())
    };
    writeln!(output, "\nDocuments with a server:")?;
    for doc in held {
        writeln!(output, "  {}", describe_held(doc))?;
    }
    let question = format!(
        "\nMay the daemon upload the {} document(s) above to their servers?\n\
         It would send their commits, comments and suggestions, now and from now on.\n\
         Until you allow it, they stay on this machine unless you run `verso push`.\n  \
         a      upload all\n  \
         k      keep all local\n  \
         s      some: ask about each\n  \
         Enter  decide later\n\
         Your answer:",
        held.len()
    );
    let answer = ask(output, input, &question)?;
    Ok(match answer.as_str() {
        "a" | "all" => vec![Some(true); held.len()],
        "k" | "keep" | "keep local" | "keep all local" => vec![Some(false); held.len()],
        "s" | "some" => {
            let remote = |d: &HeldDocument| {
                let url = d.remote_url.trim_end_matches('/').to_string();
                (url, d.doc_id.clone())
            };
            let mut groups: Vec<(_, Vec<usize>)> = Vec::new();
            for (i, doc) in held.iter().enumerate() {
                match groups.iter_mut().find(|(r, _)| *r == remote(doc)) {
                    Some((_, copies)) => copies.push(i),
                    None => groups.push((remote(doc), vec![i])),
                }
            }
            let mut decided = vec![None; held.len()];
            for (n, (_, copies)) in groups.iter().enumerate() {
                let names: Vec<_> = copies.iter().map(|&i| describe_held(&held[i])).collect();
                let question = format!(
                    "\n{} of {}: {}\n  Upload? [y]es, [k]eep local, Enter to decide later, \
                     [q]uit to leave the rest for later:",
                    n + 1,
                    groups.len(),
                    names.join("\n  and its copy ")
                );
                let answer = match ask(output, input, &question)?.as_str() {
                    "y" | "yes" => Some(true),
                    "k" | "keep" | "keep local" | "n" | "no" => Some(false),
                    "q" | "quit" => break,
                    _ => None,
                };
                for &i in copies {
                    decided[i] = answer;
                }
            }
            decided
        }
        _ => vec![None; held.len()],
    })
}

/// `verso daemon allow` and `keep-local`: whether the daemon may upload these
/// documents, or with `all`, those that wait for an answer. Works without a
/// daemon; a running one sees the change in `state.db`.
pub fn set_upload(files: Vec<PathBuf>, all: bool, may_upload: bool, quiet: bool) -> Result<()> {
    let docs = if all {
        let docs = consent::undecided()?;
        if docs.is_empty() && !quiet {
            println!("no documents are waiting for a decision");
        }
        docs
    } else {
        let find = |file: &PathBuf| {
            let store = Store::open_for_file(file)?;
            let target = SyncTarget::of(&store.read_config()?).with_context(|| {
                format!(
                    "{} has no remote with a document\n  hint: run `verso share` on it first",
                    file.display()
                )
            })?;
            // The daemon only knows the documents in the index.
            index::upsert(&store.working_copy_path(), &store.stem, None, None);
            Ok((file.to_string_lossy().into_owned(), target))
        };
        files.iter().map(find).collect::<Result<Vec<_>>>()?
    };
    let remotes: Vec<_> = docs
        .iter()
        .map(|(_, t)| (t.url.as_str(), t.doc_id.as_str()))
        .collect();
    consent::decide(&remotes, may_upload).context("failed to update the document index")?;
    for (path, target) in &docs {
        let url = serve::redact_url_userinfo(&target.url);
        let url = url.escape_debug();
        if !quiet {
            match may_upload {
                true => println!("{path} may be uploaded to {url} by background sync"),
                false => println!("{path} is not uploaded to {url} by background sync"),
            }
        }
        if may_upload && is_excluded_now(Path::new(path)) {
            eprintln!(
                "note: {path} is still excluded from background sync\n  \
                 hint: to allow it, run `verso daemon include` on it"
            );
        }
        if may_upload {
            note_if_archived(Path::new(path));
        }
    }
    Ok(())
}

/// Say on stderr if the document at `path` is archived, for commands after
/// which the user may expect it to be synced.
pub(crate) fn note_if_archived(path: &Path) {
    let is_archived = Store::open_for_file(path).and_then(|s| index::is_archived(&s));
    if is_archived.unwrap_or(false) {
        eprintln!(
            "note: {} is archived, so background sync leaves it alone\n  \
             hint: unarchive it on verso's home page (run `verso open` without a file)",
            path.display()
        );
    }
}

/// Whether the document at `path` is excluded from syncing, without waiting
/// for a store that is in use.
fn is_excluded_now(path: &Path) -> bool {
    let Ok(store) = Store::open_for_file(path) else {
        return false;
    };
    let config = crate::catalog::read_config_now(&store);
    config.is_some_and(|c| index::is_excluded(&store, Some(&c)).unwrap_or(false))
}

/// The documents `verso open <path>` names: a `.md` file, or every document
/// directly in a directory.
fn docs_at(path: &Path) -> Result<Vec<String>> {
    let path = std::path::absolute(path)?;
    // A store can outlive its working copy, which has nothing to show.
    let mut files: Vec<PathBuf> = if serve::looks_like_doc_file(&path) {
        let file = Store::open_for_file(&path)?.working_copy_path();
        if !file.exists() {
            bail!("file not found: {}", file.display());
        }
        vec![file]
    } else {
        let docs = serve::discover_folder(&path)?;
        let files: Vec<PathBuf> = docs
            .values()
            .map(|s| s.working_copy_path())
            .filter(|f| f.is_file())
            .collect();
        if files.is_empty() {
            bail!(
                "no verso document found in {} (run `verso new <file.md>` to create one)",
                path.display()
            );
        }
        files
    };
    files.sort();
    files
        .into_iter()
        .map(|f| {
            f.into_os_string()
                .into_string()
                .map_err(|f| anyhow::anyhow!("path is not valid UTF-8: {}", f.to_string_lossy()))
        })
        .collect()
}

const SYNC_DOCUMENT: &str = "mutation Sync($id: ID!) {
    syncDocument(docId: $id) {
        state headChange head remoteHead pushed unpushed held assetConflictCount message
        heldBackReviewCount assetRestoreError
        discardedText { revId lwwCount wholeDocument }
    }
}";

/// `verso daemon sync <file>`: have the daemon sync a document now.
pub async fn sync(file: PathBuf, quiet: bool) -> Result<()> {
    let paths = docs_at(&file)?;
    let [path] = paths.as_slice() else {
        bail!(
            "{} holds several documents; name one of their .md files",
            file.display()
        );
    };
    let (running, is_new) = DaemonHome::locate()?.ensure_running(quiet).await?;
    let register = "mutation Register($path: String!) { registerDocument(path: $path) { id } }";
    let vars = serde_json::json!({ "path": path });
    let data = running.graphql(register, vars, RESPOND_TIMEOUT).await?;
    let id = data["registerDocument"]["id"]
        .as_str()
        .context("unexpected response from the verso daemon")?;
    let vars = serde_json::json!({ "id": id });
    let data = running.graphql(SYNC_DOCUMENT, vars, SYNC_TIMEOUT).await?;
    let result = &data["syncDocument"];
    let message = result["message"].as_str().unwrap_or_default();
    let state = result["state"].as_str();
    // A sync that couldn't finish may have changed something first: a retry
    // that merged before the file was edited, say.
    if !quiet {
        print!("{}", format_sync_result(result, Path::new(path))?);
    }
    if let Some(error) = result["assetRestoreError"].as_str() {
        eprintln!("warning: {error}; the next sync tries again");
    }
    if result["held"].as_bool() == Some(true) {
        let command = cli::verso_command(&["daemon", "allow"], &[path], cfg!(windows));
        eprintln!(
            "note: not uploaded, as you haven't allowed that for background sync\n  \
             hint: run `{command}`, or `verso push` to upload once"
        );
    }
    if is_new {
        settle_held(&running, false).await;
    }
    match state {
        Some("SYNCED") => Ok(()),
        Some("REMOTE_AHEAD") => {
            eprintln!(
                "warning: {path} has changes on its remote that weren't brought in: {message}"
            );
            Ok(())
        }
        Some("CONFLICT") => bail!(
            "{path} can't be synced: {message}\n{}",
            crate::guide::hint("merge")
        ),
        _ => bail!("unexpected response from the verso daemon"),
    }
}

/// `verso daemon exclude <file>` and `include <file>`. A running daemon sees
/// the change in the index; without one it applies when it starts.
pub fn set_excluded(file: PathBuf, excluded: bool, quiet: bool) -> Result<()> {
    let store = Store::open_for_file(&file)?;
    index::exclude(&store, excluded)?;
    if !quiet {
        let file = file.display();
        match excluded {
            true => println!("{file} is excluded from background sync"),
            false => println!("{file} is included in background sync"),
        }
    }
    if !excluded && !quiet {
        note_if_archived(&file);
    }
    Ok(())
}

/// `verso daemon relocate`. Works without a daemon; a running one sees the
/// change in `state.db`.
pub fn relocate(old: &Path, new: &Path, quiet: bool) -> Result<()> {
    let entry = index::relocate_from(old, new)?;
    if !quiet {
        println!("{} is now at {}", old.display(), entry.path);
    }
    Ok(())
}

/// What to say after a commit about the daemon, if one is running: that it
/// pushes the commit, or that it would if the user allowed it. Doesn't talk to
/// the daemon, so it never waits, and any trouble finding out counts as no.
pub(crate) fn commit_notice(store: &Store) -> Option<String> {
    let target = SyncTarget::of(&store.read_config().ok()?)?;
    let home = DaemonHome::locate().ok()?;
    let syncs = target.auto_push
        && home.is_locked().ok()?
        && home.read_info()?.background_sync
        && !index::is_path_excluded(&store.working_copy_path()).ok()?
        && !index::is_archived(store).ok()?;
    let consent = consent::of(&target.url, &target.doc_id).ok()?;
    match consent.upload {
        _ if !syncs || consent.is_deleted => None,
        Some(true) => Some(format!("syncing to {}", target.name)),
        Some(false) => None,
        None => Some(format!(
            "not syncing to {} until you allow it: run `{}`",
            target.name,
            crate::sync::allow_command(store)
        )),
    }
}

/// What a `syncDocument` result says changed in the document at `file`.
fn format_sync_result(result: &serde_json::Value, file: &Path) -> Result<String> {
    let short = |field: &str| {
        let rev = result[field].as_str().unwrap_or("?");
        rev.get(..12).unwrap_or(rev).to_string()
    };
    let discarded: Vec<DiscardedText> = serde_json::from_value(result["discardedText"].clone())
        .context("unexpected response from the verso daemon")?;
    let mut settled = describe_discarded(&discarded, file);
    let assets = result["assetConflictCount"].as_u64().unwrap_or(0);
    if assets > 0 {
        settled += &format!(
            "  {assets} asset file(s) changed on both sides kept the newer side's bytes; the \
             others are in the history\n"
        );
    }
    let mut out = String::new();
    match result["headChange"].as_str() {
        // A sync that merged can end in a fast-forward: its push lost a race
        // to someone who had built on the same merge.
        Some("FAST_FORWARD") if !settled.is_empty() => {
            out += &format!(
                "Merged the remote's changes, then fast-forwarded to {}\n",
                short("head")
            );
        }
        Some("FAST_FORWARD") => out += &format!("Fast-forwarded to {}\n", short("head")),
        Some("MERGE") => {
            out += &format!("Merged the remote's changes as {}\n", short("head"));
        }
        _ => {}
    }
    out += &settled;
    if result["pushed"].as_bool() == Some(true) {
        out += &format!("Pushed (remote head: {})\n", short("remoteHead"));
    }
    if result["unpushed"].as_bool() == Some(true) {
        out += "Not pushed, as auto_push is off; run `verso push` to publish.\n";
    }
    if out.is_empty() && result["state"] == "SYNCED" {
        out += "Already up to date.\n";
    }
    Ok(out)
}

/// Whether to ask the user something after starting the daemon.
fn can_ask(quiet: bool) -> bool {
    use std::io::IsTerminal;
    !quiet && std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// `verso daemon start`.
pub async fn start(quiet: bool) -> Result<()> {
    let home = DaemonHome::locate()?;
    match home.find().await? {
        Found::Stopped => {}
        Found::Running(running) => bail!(already_running(Some(running.info))),
        Found::Unresponsive(info) => bail!(home.unresponsive_message(info.as_ref())),
    }
    let running = home.start(resolve_port(None, DEFAULT_PORT)?, false).await?;
    report_started(&running, quiet);
    settle_held(&running, can_ask(quiet)).await;
    Ok(())
}

fn report_started(running: &Running, quiet: bool) {
    if !quiet {
        println!(
            "verso daemon started on {} (pid {})",
            running.info.url(""),
            running.info.pid
        );
    }
}

/// `verso daemon stop`. Stopping a daemon that isn't running succeeds.
pub async fn stop(quiet: bool) -> Result<()> {
    let home = DaemonHome::locate()?;
    let found = home.find().await?;
    let stopped = home.stop_found(found).await?;
    if !quiet {
        match stopped {
            Some(info) => println!("verso daemon stopped (pid {})", info.pid),
            None => println!("verso daemon is not running"),
        }
    }
    Ok(())
}

/// `verso daemon restart`: also replaces the token.
pub async fn restart(quiet: bool) -> Result<()> {
    let home = DaemonHome::locate()?;
    let found = home.find().await?;
    // Checked before stopping anything.
    let current_port = match &found {
        Found::Running(Running { info, .. }) | Found::Unresponsive(Some(info)) => info.port,
        _ => DEFAULT_PORT,
    };
    let port = resolve_port(None, current_port)?;
    if let Found::Running(Running { info, .. }) | Found::Unresponsive(Some(info)) = &found {
        check_new_port(port, info).await?;
    }
    let old_token = home.read_token();

    home.stop_found(found).await?;
    let running = home.start(port, true).await?;
    if old_token.as_deref() == Some(&running.token) {
        bail!("another command started the daemon first, so its token was not replaced; run `verso daemon restart` again");
    }
    report_started(&running, quiet);
    settle_held(&running, can_ask(quiet)).await;
    Ok(())
}

/// `verso daemon status`. Fails when the daemon isn't running.
pub async fn status() -> Result<()> {
    let running = DaemonHome::locate()?.expect_running().await?;
    let status = running.status().await?;

    let info = &running.info;
    println!("verso daemon is running");
    println!("  pid:          {}", info.pid);
    println!("  version:      {} (build {})", info.version, info.build_id);
    println!("  port:         {}", info.port);
    println!("  uptime:       {}", format_uptime(status.uptime_seconds));
    println!("  active syncs: {}", status.active_syncs);
    println!("  documents:    {}", status.documents.len());
    for doc in &status.documents {
        println!("    {}  {}", doc.local_id, doc.path);
    }
    if !status.held.is_empty() {
        println!("  not uploaded until you allow it: {}", status.held.len());
        for doc in &status.held {
            println!("    {}", describe_held(doc));
        }
        println!("    hint: {ALLOW_HINT}");
    }
    if info.is_outdated() && !info.foreground {
        eprintln!(
            "warning: the daemon is an older build than this verso ({VERSION}, build {}); \
             `verso open` will restart it",
            build_id()
        );
    } else if !info.is_this_build() {
        eprintln!("warning: {}", other_build_message(info));
    }
    Ok(())
}

/// `verso daemon token`.
pub async fn token() -> Result<()> {
    println!("{}", DaemonHome::locate()?.expect_running().await?.token);
    Ok(())
}

fn format_uptime(seconds: u64) -> String {
    let (days, hours, minutes) = (seconds / 86400, seconds / 3600 % 24, seconds / 60 % 60);
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds}s"),
        (0, 0, m) => format!("{m}m {}s", seconds % 60),
        (0, h, m) => format!("{h}h {m}m"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

// ---------------------------------------------------------------------------
// The daemon process
// ---------------------------------------------------------------------------

struct Control {
    catalog: Arc<Catalog>,
    coordinator: Arc<Coordinator>,
    registry: Arc<DocRegistry>,
    sessions: Arc<Sessions>,
    started: Instant,
    shutdown: tokio::sync::Notify,
}

/// Options of `verso daemon run`.
pub struct RunOptions {
    pub port: Option<u16>,
    /// How [`DaemonHome::start`] runs it.
    pub detached: bool,
    pub rotate_token: bool,
    /// Serve documents without credentials. Control routes still need the token.
    pub no_auth: bool,
    pub allow_origins: Vec<String>,
}

/// `verso daemon run`: be the daemon, until told to stop.
pub async fn run(options: RunOptions) -> Result<()> {
    let RunOptions {
        port,
        detached,
        rotate_token,
        no_auth,
        allow_origins,
    } = options;
    let home = DaemonHome::locate()?;
    let port = resolve_port(port, DEFAULT_PORT)?;
    home::create_state_dir(&home.0)
        .with_context(|| format!("failed to create {}", home.0.display()))?;

    // Never unlocked by hand, even on the way out: "unlocked" has to mean the
    // process is gone.
    let _lock = std::mem::ManuallyDrop::new(home.acquire_lock().await?);
    // Left by a daemon that was killed; its PID must not be mistaken for ours.
    let _ = std::fs::remove_file(home.info_path());

    // No scanning for a free port: there is one daemon, at a known address.
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(listener) => listener,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            bail!(port_taken_message(port, probe_port(port).await))
        }
        Err(e) => return Err(e).with_context(|| format!("failed to bind port {port}")),
    };

    let port = listener.local_addr()?.port();
    let sessions = Arc::new(Sessions::new(&home.prepare_token(rotate_token)?, port));
    let registry = DocRegistry::daemon();
    let catalog = Catalog::new(registry.clone());
    let coordinator = Coordinator::new(catalog.clone(), registry.clone(), Timing::default());
    let coordinator = Arc::new(coordinator);
    let control = Arc::new(Control {
        catalog: catalog.clone(),
        coordinator: coordinator.clone(),
        registry: registry.clone(),
        sessions: sessions.clone(),
        started: Instant::now(),
        shutdown: tokio::sync::Notify::new(),
    });

    let info = DaemonInfo {
        pid: std::process::id(),
        port,
        version: VERSION.to_string(),
        build_id: build_id(),
        started_at: crate::time::now_iso8601(),
        foreground: !detached,
        exe: current_exe(),
        background_sync: true,
    };
    home.write_private(&home.info_path(), &serde_json::to_vec_pretty(&info)?)?;
    eprintln!(
        "{} verso daemon {VERSION} (pid {}) → {}",
        info.started_at,
        info.pid,
        info.url("")
    );
    if no_auth {
        eprintln!(
            "warning: --no-auth: any program on this machine can read and change your documents"
        );
    }

    // A large index takes a while to load. Requests that need it wait for this
    // (`refresh` runs one at a time); starting up doesn't.
    catalog.start();
    coordinator.start();

    let process = graphql::Process {
        pid: info.pid,
        port,
        version: info.version,
        build_id: info.build_id,
        started_at: info.started_at,
        started: control.started,
    };
    let app = guard::protect(
        serve::build_router(registry.clone())
            .merge(graphql::router(
                process,
                sessions.clone(),
                registry,
                catalog,
                coordinator,
            ))
            .merge(control_router(control.clone())),
        Guard {
            kind: ServerKind::Daemon,
            port,
            allow_origins,
            sessions: (!no_auth).then_some(sessions),
        },
    );
    let (drain, draining) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, app).with_graceful_shutdown(async {
        let _ = draining.await;
    });
    let result = tokio::select! {
        result = server.into_future() => result.context("server error"),
        () = async {
            tokio::select! {
                () = control.shutdown.notified() => {}
                () = stop_signal(detached) => {}
            }
            let _ = drain.send(());
            tokio::time::sleep(DRAIN_TIMEOUT).await;
        } => Ok(()),
    };
    let _ = std::fs::remove_file(home.info_path());
    eprintln!("{} verso daemon stopped", crate::time::now_iso8601());
    result
}

/// Wait for a signal to stop. A detached daemon ignores SIGHUP, which it may
/// get when the terminal that started it closes.
async fn stop_signal(detached: bool) {
    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let on = |kind| async move {
            match signal(kind) {
                Ok(mut s) => {
                    s.recv().await;
                }
                Err(_) => std::future::pending().await,
            }
        };
        let hangup = async {
            on(SignalKind::hangup()).await;
            if detached {
                // The handler stays installed, so later ones are ignored too.
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            () = interrupt => {}
            () = on(SignalKind::terminate()) => {}
            () = hangup => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = detached;
        interrupt.await;
    }
}

/// The routes the CLI controls the daemon with. All need the Bearer token,
/// even with `--no-auth`; a browser session isn't enough.
fn control_router(control: Arc<Control>) -> Router {
    Router::new()
        .route("/daemon/ping", get(get_ping))
        .route("/daemon/status", get(get_status))
        .route("/daemon/register", post(post_register))
        .route("/daemon/nonce", post(post_nonce))
        .route("/daemon/shutdown", post(post_shutdown))
        .route_layer(middleware::from_fn_with_state(
            control.clone(),
            require_token,
        ))
        .with_state(control)
}

async fn require_token(
    State(control): State<Arc<Control>>,
    request: Request,
    next: Next,
) -> Response {
    if !control.sessions.has_token(request.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
            Json(serde_json::json!({
                "error": "missing or wrong token (see `verso daemon token`)"
            })),
        )
            .into_response();
    }
    next.run(request).await
}

/// Whether this is the caller's daemon. Must stay cheap: every command that
/// uses the daemon asks, and a large index makes listing documents slow.
async fn get_ping() -> Json<serde_json::Value> {
    Json(serde_json::json!({"status": "ok"}))
}

async fn get_status(State(control): State<Arc<Control>>) -> Json<DaemonStatus> {
    let (registry, catalog) = (control.registry.clone(), control.catalog.clone());
    let (documents, held) = serve::spawn_blocking(move || {
        if let Err(e) = catalog.refresh() {
            eprintln!("warning: {e:#}");
        }
        (registry.registered(), catalog.held())
    })
    .await;
    Json(DaemonStatus {
        uptime_seconds: control.started.elapsed().as_secs(),
        active_syncs: control.coordinator.followed_count(),
        documents,
        held,
    })
}

async fn post_register(
    State(control): State<Arc<Control>>,
    Json(request): Json<RegisterRequest>,
) -> Response {
    let paths: Vec<PathBuf> = request.paths.iter().map(PathBuf::from).collect();
    // A relative path would resolve against the daemon's directory.
    if let Some(path) = paths.iter().find(|p| !p.is_absolute()) {
        return bad_request(format!("path is not absolute: {}", path.display()));
    }
    let registry = control.registry.clone();
    match serve::spawn_blocking(move || registry.register(&paths)).await {
        Ok(documents) => Json(RegisterResponse { documents }).into_response(),
        Err(e) => bad_request(format!("{e:#}")),
    }
}

/// `POST /daemon/nonce`: a single-use nonce that signs a browser in.
async fn post_nonce(State(control): State<Arc<Control>>) -> Response {
    match control.sessions.mint_nonce(Some(guard::NONCE_LIFETIME)) {
        Ok(nonce) => Json(NonceResponse { nonce }).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("{e:#}") })),
        )
            .into_response(),
    }
}

fn bad_request(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": message })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct ShutdownQuery {
    pid: Option<u32>,
}

/// `POST /daemon/shutdown[?pid=<pid>]`. With `pid`, only that daemon stops: an
/// upgrade keeps the port and token, so a command that looked just before one
/// would otherwise stop the new daemon.
async fn post_shutdown(
    State(control): State<Arc<Control>>,
    Query(query): Query<ShutdownQuery>,
) -> Response {
    if query.pid.is_some_and(|pid| pid != std::process::id()) {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "that daemon has already been replaced"})),
        )
            .into_response();
    }
    control.shutdown.notify_one();
    Json(serde_json::json!({"status": "stopping"})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home() -> (tempfile::TempDir, DaemonHome) {
        let dir = tempfile::tempdir().unwrap();
        let home = DaemonHome(dir.path().to_path_buf());
        (dir, home)
    }

    #[test]
    fn test_other_ports_need_an_explicit_home() {
        assert!(check_port_allowed(DEFAULT_PORT, false).is_ok());
        assert!(check_port_allowed(4900, true).is_ok());
        let err = check_port_allowed(4900, false).unwrap_err().to_string();
        assert!(err.contains("VERSO_HOME"), "{err}");
    }

    #[test]
    fn test_token_is_private_kept_and_rotated() {
        let (_dir, home) = temp_home();
        let token = home.prepare_token(false).unwrap();
        assert_eq!(token.len(), 64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let set = |mode| {
                std::fs::set_permissions(home.token_path(), PermissionsExt::from_mode(mode))
                    .unwrap()
            };
            let mode = || {
                std::fs::metadata(home.token_path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777
            };
            assert_eq!(mode(), 0o600);
            set(0o644);
            home.prepare_token(false).unwrap();
            assert_eq!(mode(), 0o600, "loose permissions are tightened");
        }
        assert_eq!(home.prepare_token(false).unwrap(), token);
        assert_ne!(home.prepare_token(true).unwrap(), token);

        // A damaged file is replaced, not used as an empty password.
        std::fs::write(home.token_path(), "").unwrap();
        assert_eq!(home.prepare_token(false).unwrap().len(), 64);
    }

    #[tokio::test]
    async fn test_only_one_process_holds_the_lock() {
        let (_dir, home) = temp_home();
        assert!(!home.is_locked().unwrap(), "no lock file yet");
        let lock = home.acquire_lock().await.unwrap();
        assert!(home.is_locked().unwrap());
        let err = home.acquire_lock().await.unwrap_err().to_string();
        assert!(err.contains("already running"), "{err}");
        drop(lock);
        assert!(!home.is_locked().unwrap());
    }

    #[test]
    fn test_only_older_or_rebuilt_daemons_are_outdated() {
        let info = |version: &str, build: &str, exe: Option<String>| DaemonInfo {
            pid: 1,
            port: DEFAULT_PORT,
            version: version.into(),
            build_id: build.into(),
            started_at: String::new(),
            foreground: false,
            exe,
            background_sync: true,
        };
        assert!(!info(VERSION, &build_id(), current_exe()).is_outdated());
        assert!(info(VERSION, "rebuilt", current_exe()).is_outdated());
        assert!(!info(VERSION, "other", Some("/elsewhere/verso".into())).is_outdated());
        assert!(!info(VERSION, "other", None).is_outdated());
        assert!(info("0.0.1", "other", None).is_outdated());
        assert!(!info("999.0.0", "other", None).is_outdated());
        assert_eq!(parse_version("1.2.3-rc.1"), Some(vec![1, 2, 3]));
    }

    #[test]
    fn test_only_a_clear_answer_allows_uploads() {
        let doc = |name: &str| HeldDocument {
            path: format!("/docs/{name}.md"),
            remote_url: "https://me:secret@vso.example".into(),
            doc_id: name.into(),
            is_known_remote: true,
        };
        let held = [doc("a"), doc("b"), doc("c")];
        let ask = |answers: &str| {
            let mut output = Vec::new();
            let decided = ask_about_held(&held, &mut answers.as_bytes(), &mut output).unwrap();
            (decided, String::from_utf8(output).unwrap())
        };
        let (yes, no, later) = (Some(true), Some(false), None);
        for (answers, expected) in [
            ("a\n", [yes, yes, yes]),
            ("ALL\n", [yes, yes, yes]),
            ("k\n", [no, no, no]),
            ("s\ny\nk\n\n", [yes, no, later]),
            ("s\ny\n", [yes, later, later]),
            ("s\nwhat\nn\nyes\n", [later, no, yes]),
            ("s\ny\nq\ny\n", [yes, later, later]),
            ("", [later, later, later]),
            ("\n", [later, later, later]),
            ("y\n", [later, later, later]),
        ] {
            assert_eq!(ask(answers).0, expected, "{answers:?}");
        }
        let output = ask("").1;
        assert!(output.contains("/docs/b.md -> https://"), "{output}");
        assert!(!output.contains("secret"), "{output}");
        // However long the list is, the question comes after it.
        let (list, question) = output.split_once("May the daemon upload the 3").unwrap();
        assert!(list.contains("/docs/c.md") && !question.contains("/docs/"));
        for option in ["upload all", "keep all local", "ask about each", "later"] {
            assert!(question.contains(option), "{output}");
        }
    }

    #[test]
    fn test_copies_of_a_document_get_one_answer() {
        let doc = |path: &str, url: &str, id: &str| HeldDocument {
            path: path.into(),
            remote_url: url.into(),
            doc_id: id.into(),
            is_known_remote: true,
        };
        let held = [
            doc("/a.md", "https://vso.example", "1"),
            doc("/b.md", "https://vso.example", "2"),
            doc("/copy.md", "https://vso.example/", "1"),
        ];
        let mut output = Vec::new();
        let decided = ask_about_held(&held, &mut "s\ny\nq\n".as_bytes(), &mut output).unwrap();
        assert_eq!(decided, [Some(true), None, Some(true)]);
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("1 of 2: /a.md") && output.contains("and its copy /copy.md"));
    }

    #[test]
    fn test_many_held_documents_are_only_counted() {
        let doc = |i: usize| HeldDocument {
            path: format!("/docs/{i}.md"),
            remote_url: "https://vso.example".into(),
            doc_id: i.to_string(),
            is_known_remote: true,
        };
        let docs: Vec<_> = (0..120).map(doc).collect();
        let few = held_note(&docs[..LIST_LIMIT], false);
        assert!(few.contains("/docs/9.md") && few.contains("daemon allow"));
        for note in [held_note(&docs, false), held_note(&docs[..2], true)] {
            assert_eq!(note.lines().count(), 3, "{note}");
            assert!(!note.contains("/docs/"), "{note}");
            assert!(note.contains("daemon status") && note.contains("daemon allow --all"));
        }
        assert!(held_note(&docs, false).contains("120 document(s)"));
    }

    #[test]
    fn test_format_uptime() {
        assert_eq!(format_uptime(42), "42s");
        assert_eq!(format_uptime(125), "2m 5s");
        assert_eq!(format_uptime(3 * 3600 + 60), "3h 1m");
        assert_eq!(format_uptime(2 * 86400 + 3600), "2d 1h");
    }

    /// A merge whose push lost a race can be followed by a fast-forward. What
    /// the merge discarded is still reported.
    #[test]
    fn sync_result_reports_discarded_text_after_a_fast_forward() {
        let result = |discarded: serde_json::Value, assets: usize| {
            serde_json::json!({
                "state": "SYNCED", "headChange": "FAST_FORWARD", "pushed": false,
                "head": "aaaaaaaaaaaaaaaa", "remoteHead": "aaaaaaaaaaaaaaaa",
                "assetConflictCount": assets, "discardedText": discarded,
            })
        };
        let file = Path::new("/d/plan.md");
        let lost = serde_json::json!([
            { "revId": "bbbbbbbbbbbbbbbb", "lwwCount": 1, "wholeDocument": false }
        ]);
        let out = format_sync_result(&result(lost, 1), file).unwrap();
        assert!(out.contains("fast-forwarded to aaaaaaaaaaaa\n"), "{out}");
        assert!(
            out.contains("verso show /d/plan.md bbbbbbbbbbbb\n"),
            "{out}"
        );
        assert!(out.contains("1 asset file(s)"), "{out}");

        let out = format_sync_result(&result(serde_json::json!([]), 0), file).unwrap();
        assert_eq!(out, "Fast-forwarded to aaaaaaaaaaaa\n");
    }

    #[test]
    fn sync_result_reports_text_discarded_by_a_merge() {
        for (whole, says) in [
            (false, "2 overlapping edit(s) kept the newer side's text"),
            (true, cli::WHOLE_DOCUMENT_KEPT),
        ] {
            let result = serde_json::json!({
                "state": "SYNCED", "headChange": "MERGE", "pushed": true,
                "head": "aaaaaaaaaaaaaaaa", "remoteHead": "aaaaaaaaaaaaaaaa",
                "assetConflictCount": 0, "discardedText": [
                    { "revId": "bbbbbbbbbbbbbbbb", "lwwCount": 2, "wholeDocument": whole }
                ],
            });
            let out = format_sync_result(&result, Path::new("/d/plan.md")).unwrap();
            let start = "Merged the remote's changes as aaaaaaaaaaaa\n";
            assert!(out.starts_with(start), "{out}");
            assert!(out.contains(says), "{out}");
            let command = "verso show /d/plan.md bbbbbbbbbbbb\n";
            assert!(out.contains(command), "{out}");
            assert!(
                out.ends_with("Pushed (remote head: aaaaaaaaaaaa)\n"),
                "{out}"
            );
        }
    }
}
