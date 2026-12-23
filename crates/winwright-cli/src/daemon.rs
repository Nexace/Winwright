//! Per-user local daemon (`winwright serve`) keeping a warm `Engine` alive so repeated CLI
//! commands avoid cold UIA/capture startup. Listens on `127.0.0.1:0` and authenticates every
//! request with a random 256-bit token stored in a user-private file.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use winwright_contracts::{WinwrightError, WinwrightResult};

use crate::args::Command;

/// Maximum serialized request line accepted by the daemon (1 MiB).
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// Maximum serialized response line accepted by the client (16 MiB).
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(150);
const IO_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DaemonInfo {
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DaemonRequest {
    pub token: String,
    pub session: String,
    pub json: bool,
    pub cwd: Option<PathBuf>,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DaemonResponse {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

/// Interactive, long-lived, or daemon-control commands must never be forwarded to a running daemon.
pub(crate) fn is_forwardable(command: &Command) -> bool {
    !matches!(
        command,
        Command::Version
            | Command::Config
            | Command::Mcp(_)
            | Command::Serve(_)
            | Command::Audit(_)
            | Command::Doctor
            | Command::Setup(_)
            | Command::Inspector
    )
}

/// Default per-user path for `daemon.json`.
pub(crate) fn info_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|d| d.join("winwright").join("daemon.json"))
}

/// Constant-time byte slice comparison.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

pub(crate) fn write_info_atomic(path: &Path, info: &DaemonInfo) -> WinwrightResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            WinwrightError::invalid(format!("cannot create {}: {e}", parent.display()))
        })?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec(info)
        .map_err(|e| WinwrightError::invalid(format!("cannot serialize daemon info: {e}")))?;
    let mut file = fs::File::create(&tmp)
        .map_err(|e| WinwrightError::invalid(format!("cannot create {}: {e}", tmp.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    file.write_all(&data)
        .and_then(|()| file.sync_all())
        .map_err(|e| WinwrightError::invalid(format!("cannot write {}: {e}", tmp.display())))?;
    drop(file);
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        WinwrightError::invalid(format!("cannot activate {}: {e}", path.display()))
    })?;
    Ok(())
}

pub(crate) fn read_info(path: &Path) -> Option<DaemonInfo> {
    let raw = fs::read(path).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// Removes `path` on drop so stale daemon metadata does not linger after exit.
pub(crate) struct InfoFileGuard(PathBuf);

impl InfoFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }
}

impl Drop for InfoFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Reads a single `\n`-terminated line up to `max_bytes`.
pub(crate) fn read_bounded_line(
    reader: &mut impl BufRead,
    max_bytes: usize,
) -> std::io::Result<String> {
    let mut buf = Vec::new();
    let mut limited = Read::take(&mut *reader, (max_bytes + 1) as u64);
    let n = limited.read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "connection closed before newline",
        ));
    }
    if buf.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "message exceeds size limit",
        ));
    }
    String::from_utf8(buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
}

/// Sends one request to a running daemon if reachable; returns `None` when no daemon is active
/// so callers fall back seamlessly to local execution. Removes stale `daemon.json` files whose PID
/// is no longer alive.
pub(crate) fn try_forward(
    path: &Path,
    session: &str,
    json: bool,
    args: &[String],
) -> Option<DaemonResponse> {
    try_forward_with(path, session, json, args, winwright_win32::is_process_alive)
}

pub(crate) fn try_forward_with(
    path: &Path,
    session: &str,
    json: bool,
    args: &[String],
    is_alive: impl FnOnce(u32) -> bool,
) -> Option<DaemonResponse> {
    let info = read_info(path)?;
    if !is_alive(info.pid) {
        let _ = fs::remove_file(path);
        return None;
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], info.port));
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).ok()?;
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let req = DaemonRequest {
        token: info.token,
        session: session.to_owned(),
        json,
        cwd: std::env::current_dir().ok(),
        args: args.to_vec(),
    };
    let mut line = serde_json::to_string(&req).ok()?;
    line.push('\n');
    stream.write_all(line.as_bytes()).ok()?;
    stream.flush().ok()?;
    let mut reader = BufReader::new(stream);
    let resp_line = read_bounded_line(&mut reader, MAX_RESPONSE_BYTES).ok()?;
    serde_json::from_str(&resp_line).ok()
}

/// Handles one raw client TCP stream: validates framing, enforces token auth, invokes `dispatch`,
/// and writes the single-line JSON response.
pub(crate) fn handle_connection(
    stream: TcpStream,
    expected_token: &str,
    dispatch: impl FnOnce(DaemonRequest) -> DaemonResponse,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let Ok(writer_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut writer = writer_stream;
    let Ok(line) = read_bounded_line(&mut reader, MAX_REQUEST_BYTES) else {
        return;
    };
    let Ok(req) = serde_json::from_str::<DaemonRequest>(&line) else {
        let resp = DaemonResponse {
            stdout: String::new(),
            stderr: "error [INVALID_REQUEST]: malformed daemon request\n".into(),
            exit_code: 1,
        };
        let _ = write_response(&mut writer, &resp);
        return;
    };
    if !constant_time_eq(req.token.as_bytes(), expected_token.as_bytes()) {
        let resp = DaemonResponse {
            stdout: String::new(),
            stderr: "error [ACTION_BLOCKED]: invalid daemon token\n".into(),
            exit_code: 1,
        };
        let _ = write_response(&mut writer, &resp);
        return;
    }
    let resp = dispatch(req);
    let _ = write_response(&mut writer, &resp);
}

fn write_response(writer: &mut impl Write, resp: &DaemonResponse) -> std::io::Result<()> {
    let mut line = serde_json::to_string(resp)?;
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

/// Binds a loopback listener on an ephemeral port and writes `daemon.json`.
pub(crate) fn bind_listener(
    path: &Path,
    token: String,
) -> WinwrightResult<(TcpListener, DaemonInfo, InfoFileGuard)> {
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| WinwrightError::BackendUnavailable {
            backend: "serve".into(),
            reason: format!("cannot bind 127.0.0.1:0: {e}"),
        })?;
    let port = listener
        .local_addr()
        .map_err(|e| WinwrightError::BackendUnavailable {
            backend: "serve".into(),
            reason: format!("cannot read bound port: {e}"),
        })?
        .port();
    let info = DaemonInfo {
        port,
        token,
        pid: std::process::id(),
    };
    write_info_atomic(path, &info)?;
    Ok((listener, info, InfoFileGuard::new(path.to_path_buf())))
}

/// Accepts connections on `listener` in a background thread, forwarding requests onto `tx`.
pub(crate) fn spawn_accept_loop(
    listener: TcpListener,
    token: String,
    tx: tokio::sync::mpsc::Sender<(DaemonRequest, tokio::sync::oneshot::Sender<DaemonResponse>)>,
) {
    let _ = std::thread::Builder::new()
        .name("winwright-serve-accept".into())
        .spawn(move || {
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else {
                    continue;
                };
                let token = token.clone();
                let tx = tx.clone();
                handle_connection(stream, &token, move |req| {
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    if tx.blocking_send((req, reply_tx)).is_err() {
                        return DaemonResponse {
                            stdout: String::new(),
                            stderr: "error [BACKEND_UNAVAILABLE]: daemon shutting down\n".into(),
                            exit_code: 1,
                        };
                    }
                    reply_rx.blocking_recv().unwrap_or_else(|_| DaemonResponse {
                        stdout: String::new(),
                        stderr: "error [BACKEND_UNAVAILABLE]: daemon dropped request\n".into(),
                        exit_code: 1,
                    })
                });
            }
        });
}

/// Runs the async daemon loop until `shutdown` fires or `idle` elapses with no requests (and no
/// running background process sessions).
pub(crate) async fn serve_loop<F, Fut>(
    mut rx: tokio::sync::mpsc::Receiver<(
        DaemonRequest,
        tokio::sync::oneshot::Sender<DaemonResponse>,
    )>,
    idle: Option<Duration>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    has_running_sessions: impl Fn() -> bool,
    mut handle: F,
) where
    F: FnMut(DaemonRequest) -> Fut,
    Fut: std::future::Future<Output = DaemonResponse>,
{
    let mut last_activity = Instant::now();
    loop {
        if *shutdown.borrow() {
            tracing::info!("daemon shutdown signal received; shutting down");
            break;
        }
        let wait = match idle {
            Some(limit) => {
                let elapsed = last_activity.elapsed();
                if elapsed >= limit {
                    if has_running_sessions() {
                        last_activity = Instant::now();
                        limit
                    } else {
                        tracing::info!("daemon idle timeout reached; shutting down");
                        break;
                    }
                } else {
                    limit - elapsed
                }
            }
            None => Duration::from_secs(3600),
        };
        let sleep = tokio::time::sleep(wait);
        tokio::pin!(sleep);
        tokio::select! {
            () = async {
                loop {
                    if *shutdown.borrow() {
                        return;
                    }
                    if shutdown.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            } => {
                tracing::info!("daemon shutdown signal received; shutting down");
                break;
            }
            msg = rx.recv() => match msg {
                Some((req, reply)) => {
                    last_activity = Instant::now();
                    let resp = handle(req).await;
                    let _ = reply.send(resp);
                }
                None => break,
            },
            () = &mut sleep => {
                if let Some(limit) = idle
                    && last_activity.elapsed() >= limit
                {
                    if has_running_sessions() {
                        last_activity = Instant::now();
                    } else {
                        tracing::info!("daemon idle timeout reached; shutting down");
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn constant_time_eq_checks_exact_match() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secrex"));
        assert!(!constant_time_eq(b"secret", b"secret1"));
        assert!(!constant_time_eq(b"", b"a"));
    }

    #[test]
    fn unforwardable_commands_are_excluded() {
        for args in [
            vec!["winwright", "mcp"],
            vec!["winwright", "serve"],
            vec!["winwright", "inspector"],
            vec!["winwright", "setup"],
            vec!["winwright", "doctor"],
            vec!["winwright", "version"],
            vec!["winwright", "config"],
            vec!["winwright", "audit"],
        ] {
            let cli = crate::args::Cli::try_parse_from(args).unwrap();
            assert!(!is_forwardable(&cli.command.unwrap()), "should not forward");
        }
        for args in [
            vec!["winwright", "windows"],
            vec!["winwright", "snapshot"],
            vec!["winwright", "click", "--name", "Save"],
            vec!["winwright", "hover", "--x", "10", "--y", "20"],
            vec![
                "winwright",
                "drag",
                "--x",
                "0",
                "--y",
                "0",
                "--to-x",
                "10",
                "--to-y",
                "10",
            ],
            vec!["winwright", "mouse", "click", "--x", "10", "--y", "20"],
        ] {
            let cli = crate::args::Cli::try_parse_from(args).unwrap();
            assert!(is_forwardable(&cli.command.unwrap()), "should forward");
        }
    }

    #[test]
    fn loopback_forwarding_enforces_token_and_cleans_up_info_file() {
        let dir =
            std::env::temp_dir().join(format!("winwright-daemon-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("daemon.json");
        let token = "deadbeef01234567".to_owned();
        let (listener, info, guard) = bind_listener(&path, token.clone()).unwrap();
        assert_eq!(info.port, listener.local_addr().unwrap().port());
        assert!(path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        spawn_accept_loop(listener, token.clone(), tx);

        // Unauthorized token is rejected.
        let mut bad_stream = TcpStream::connect(("127.0.0.1", info.port)).unwrap();
        let bad_req = DaemonRequest {
            token: "wrong".into(),
            session: "cli".into(),
            json: false,
            cwd: None,
            args: vec!["winwright".into(), "windows".into()],
        };
        writeln!(bad_stream, "{}", serde_json::to_string(&bad_req).unwrap()).unwrap();
        let mut reader = BufReader::new(bad_stream);
        let bad_resp: DaemonResponse =
            serde_json::from_str(&read_bounded_line(&mut reader, 4096).unwrap()).unwrap();
        assert_eq!(bad_resp.exit_code, 1);
        assert!(bad_resp.stderr.contains("ACTION_BLOCKED"));

        // Valid request forwards cleanly.
        let handle = std::thread::spawn(move || {
            let (req, reply) = rx.blocking_recv().unwrap();
            assert_eq!(req.session, "work");
            let _ = reply.send(DaemonResponse {
                stdout: "ok\n".into(),
                stderr: String::new(),
                exit_code: 0,
            });
        });
        let resp = try_forward(
            &path,
            "work",
            false,
            &["winwright".into(), "windows".into()],
        )
        .expect("daemon responded");
        handle.join().unwrap();
        assert_eq!(resp.exit_code, 0);
        assert_eq!(resp.stdout, "ok\n");

        drop(guard);
        assert!(!path.exists(), "info file removed on drop");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn serve_loop_shuts_down_after_idle_timeout() {
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let started = Instant::now();
        serve_loop(
            rx,
            Some(Duration::from_millis(40)),
            shutdown_rx,
            || false,
            |_| async {
                DaemonResponse {
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: 0,
                }
            },
        )
        .await;
        assert!(started.elapsed() >= Duration::from_millis(35));
    }

    #[tokio::test]
    async fn serve_loop_shuts_down_on_signal() {
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let started = Instant::now();
        let trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = shutdown_tx.send(true);
        });
        serve_loop(
            rx,
            Some(Duration::from_secs(10)),
            shutdown_rx,
            || true,
            |_| async {
                DaemonResponse {
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: 0,
                }
            },
        )
        .await;
        trigger.await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn stale_info_file_is_removed_when_pid_is_dead() {
        let dir = std::env::temp_dir().join(format!(
            "winwright-daemon-stale-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("daemon.json");
        write_info_atomic(
            &path,
            &DaemonInfo {
                port: 12345,
                token: "deadbeef".into(),
                pid: 999_999,
            },
        )
        .unwrap();
        assert!(path.exists());
        assert!(try_forward_with(&path, "cli", false, &[], |_| false).is_none());
        assert!(!path.exists(), "stale daemon.json should be removed");
        let _ = fs::remove_dir_all(&dir);
    }
}
