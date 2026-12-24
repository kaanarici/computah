//! `computah` CLI & long-running NDJSON stdio helper binary.
//!
//! Modes:
//! - `computah --self-test` -> prints snake_case `{ ok, platform, protocol_version: 1, ... }`
//! - `computah --disclaim [args...]` -> macOS in-place TCC self-disclaim (`POSIX_SPAWN_SETEXEC`)
//! - `computah <method> [--json <params>]` -> one-shot invoke (exits non-zero when `ok == false`)
//! - `computah` (no positional method) -> long-running NDJSON stdio command loop

use std::io::{self, Write};
use std::process::ExitCode;

use computah::platform::{StartupEnv, create_native_driver};
use computah::{ComputerEngine, DEFAULT_IDLE_EXIT_SECS, NdjsonServer, ServerMessage};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.as_slice() == ["--release-on-exit"] {
        computah::release_on_exit();
        return ExitCode::SUCCESS;
    }

    // Optional macOS in-place self-disclaim re-exec (`POSIX_SPAWN_SETEXEC`, preserves PID!).
    #[cfg(target_os = "macos")]
    if args.iter().any(|a| a == "--disclaim") {
        let forwarded: Vec<String> = args.into_iter().filter(|a| a != "--disclaim").collect();
        if let Err(err) = computah::platform::macos::disclaim::exec_self_disclaimed(&forwarded) {
            drop(writeln!(io::stderr(), "computah disclaim error: {err}"));
            return ExitCode::FAILURE;
        }
        return ExitCode::FAILURE;
    }

    // Internal macOS opt-in (`COMPUTAH_AGENT_CURSOR=1`) per-agent colored virtual cursor overlay.
    #[cfg(target_os = "macos")]
    if args.first().map(String::as_str) == Some("--cursor-overlay") {
        computah::platform::macos::cursor_overlay::run_overlay_process();
        return ExitCode::SUCCESS;
    }

    let filtered: Vec<&str> = args.iter().map(String::as_str).filter(|a| *a != "--disclaim").collect();

    if matches!(filtered.first().copied(), Some("--help" | "-h")) {
        drop(writeln!(
            io::stdout(),
            "computah {} — The native computer use driver.\n\nUsage:\n  computah                             Run NDJSON stdio driver daemon\n  computah --serve-socket <path>       Run shared multi-client Unix socket daemon\n  computah --no-shared-daemon          Disable macOS shared-daemon auto-bridge\n  computah --self-test                 Print OS capabilities and permissions JSON\n  computah <method> [--json <obj>]     Run one RPC method and exit\n  computah --disclaim [args...]        macOS TCC self-disclaim re-exec\n  computah --process-ancestors <pid>   Windows: print the process and its parents as JSON\n\nMethods: health, status, displays, desktop, create_display, remove_display, apps, windows, start, observe, settle, act, preview, foreground, end_foreground, keepalive, stop, update_permissions, shutdown",
            env!("CARGO_PKG_VERSION")
        ));
        return ExitCode::SUCCESS;
    }
    if matches!(filtered.first().copied(), Some("--version" | "-V")) {
        drop(writeln!(io::stdout(), "computah {}", env!("CARGO_PKG_VERSION")));
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "windows")]
    if filtered.first().copied() == Some("--process-ancestors") {
        let Some(pid) = filtered.get(1).and_then(|p| p.parse().ok()) else {
            drop(writeln!(io::stderr(), "usage: computah --process-ancestors <pid>"));
            return ExitCode::FAILURE;
        };
        drop(writeln!(io::stdout(), "{}", computah::platform::windows::process_ancestors_json(pid)));
        return ExitCode::SUCCESS;
    }

    #[cfg(unix)]
    let (serve_socket_path, watch_pid): (Option<String>, Option<u32>) = {
        let (mut sock, mut pid) = (None, None);
        let mut iter = filtered.iter();
        while let Some(&arg) = iter.next() {
            if arg == "--serve-socket" {
                sock = iter.next().map(|s| (*s).to_string());
            } else if let Some(val) = arg.strip_prefix("--serve-socket=") {
                sock = Some(val.to_string());
            } else if arg == "--watch-pid" {
                pid = iter.next().and_then(|s| s.parse().ok());
            } else if let Some(val) = arg.strip_prefix("--watch-pid=") {
                pid = val.parse().ok();
            }
        }
        (sock, pid)
    };
    #[cfg(target_os = "macos")]
    let no_shared_daemon = filtered.contains(&"--no-shared-daemon");
    let positional: Vec<&str> = {
        let mut out = Vec::new();
        let mut skip_next = false;
        for &arg in &filtered {
            if skip_next {
                skip_next = false;
                continue;
            }
            if arg == "--serve-socket" || arg == "--watch-pid" {
                skip_next = true;
                continue;
            }
            if arg.starts_with("--serve-socket=") || arg.starts_with("--watch-pid=") || arg == "--no-shared-daemon" {
                continue;
            }
            out.push(arg);
        }
        out
    };

    let env = StartupEnv::capture();

    #[cfg(unix)]
    let wait_for_signal =
        match unix_signals(positional.first().is_none_or(|arg| arg.starts_with('-') && *arg != "--self-test")) {
            Ok(waiter) => waiter,
            Err(err) => {
                drop(writeln!(io::stderr(), "computah signal setup error: {err}"));
                return ExitCode::FAILURE;
            }
        };
    #[cfg(not(unix))]
    let wait_for_signal = None;

    // On macOS, transparently bridge multiple unbundled CLI helpers spawned under the same
    // responsible app onto one shared Unix-socket daemon so `ScreenCaptureKit` / `replayd` never
    // wedges concurrent clients. Forward `wait_for_signal` so SIGTERM/SIGINT shuts down the socket
    // cleanly with exit status 0 even while stdin remains open.
    #[cfg(target_os = "macos")]
    if serve_socket_path.is_none()
        && positional.is_empty()
        && !no_shared_daemon
        && !env.agent_cursor
        && should_use_macos_shared_daemon(&env)
        && let Some(stream) = connect_or_spawn_macos_shared_daemon()
    {
        if let Err(err) = computah::proxy_stdio_to_unix_socket(stream, wait_for_signal) {
            drop(writeln!(io::stderr(), "computah shared-daemon proxy error: {err}"));
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    let driver = create_native_driver(&env);
    let engine = ComputerEngine::new(driver);

    if positional.first().copied() == Some("--self-test") {
        let report = engine.self_test();
        match serde_json::to_string(&report) {
            Ok(json) => {
                drop(writeln!(io::stdout(), "{json}"));
                return if report.ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
            }
            Err(err) => {
                drop(writeln!(io::stderr(), "failed to encode self-test report: {err}"));
                return ExitCode::FAILURE;
            }
        }
    }

    #[cfg(unix)]
    let default_idle = if serve_socket_path.is_some() && watch_pid.is_some() { 2 } else { DEFAULT_IDLE_EXIT_SECS };
    #[cfg(not(unix))]
    let default_idle = DEFAULT_IDLE_EXIT_SECS;
    let idle_secs = env.idle_exit_secs.unwrap_or(default_idle);
    #[cfg(unix)]
    let server = {
        let s = NdjsonServer::new(engine).with_idle_exit_secs(idle_secs);
        match watch_pid {
            Some(pid) => s.with_watch_pid(pid),
            None => s,
        }
    };
    #[cfg(not(unix))]
    let server = NdjsonServer::new(engine).with_idle_exit_secs(idle_secs);

    #[cfg(unix)]
    if let Some(ref sock_path) = serve_socket_path {
        if let Err(err) = server.run_unix_socket_daemon(std::path::Path::new(sock_path), wait_for_signal) {
            drop(writeln!(io::stderr(), "computah socket daemon error: {err}"));
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    // One-shot CLI mode: `computah <method> [--json <params>]`
    if let Some(&cmd) = positional.first()
        && !cmd.starts_with('-')
    {
        let payload = match parse_cli_json_arg(&positional[1..]) {
            Ok(v) => v,
            Err(err) => {
                drop(writeln!(io::stderr(), "{err}"));
                return ExitCode::FAILURE;
            }
        };
        let (response, _) = server.dispatch_request("cli-1".to_string(), cmd, payload);
        if let Ok(json) = serde_json::to_string(&response) {
            drop(writeln!(io::stdout(), "{json}"));
        }
        return match response {
            ServerMessage::Result { ok: true, .. } => ExitCode::SUCCESS,
            _ => ExitCode::FAILURE,
        };
    }

    // Default long-running NDJSON stdio loop with real-time push events & idle-exit monitor.
    if let Err(err) = daemon_stdout().and_then(|stdout| server.run_stdio_daemon(stdout, wait_for_signal)) {
        drop(writeln!(io::stderr(), "computah stdio error: {err}"));
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(target_os = "macos")]
fn should_use_macos_shared_daemon(env: &StartupEnv) -> bool {
    !env.shared_daemon_disabled
        && env.foreground_lock_path.is_none()
        && env.idle_exit_secs.is_none_or(|secs| secs >= 30)
        && !computah::platform::macos::is_self_responsible()
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn connect_or_spawn_macos_shared_daemon() -> Option<std::os::unix::net::UnixStream> {
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant, UNIX_EPOCH};

    let exe = std::env::current_exe().ok()?;
    let mtime_secs = std::fs::metadata(&exe)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // SAFETY: `getuid()` is always safe and side-effect-free.
    let uid = unsafe { libc::getuid() };
    let resp_pid = computah::platform::macos::current_responsible_pid();
    let temp_dir = std::env::temp_dir();
    let sock_path = temp_dir.join(format!("computah-daemon-{uid}-{resp_pid}-{mtime_secs}.sock"));

    if let Ok(stream) = UnixStream::connect(&sock_path) {
        return Some(stream);
    }

    cleanup_stale_shared_daemon_files(&temp_dir, uid, &sock_path);

    let lock_path = temp_dir.join(format!("computah-daemon-{uid}-{resp_pid}-{mtime_secs}.lock"));
    let lock_file = OpenOptions::new().create(true).read(true).write(true).truncate(false).open(&lock_path).ok()?;
    // SAFETY: `lock_file` is an open file descriptor owned by this function.
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return None;
    }
    if let Ok(stream) = UnixStream::connect(&sock_path) {
        return Some(stream);
    }
    if std::fs::symlink_metadata(&sock_path).ok().is_some_and(|m| m.file_type().is_socket()) {
        drop(std::fs::remove_file(&sock_path));
    }

    let mut cmd = Command::new(&exe);
    cmd.arg("--serve-socket")
        .arg(&sock_path)
        .arg("--watch-pid")
        .arg(resp_pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;

    let deadline = Instant::now() + Duration::from_millis(2_500);
    while Instant::now() < deadline {
        if let Ok(stream) = UnixStream::connect(&sock_path) {
            return Some(stream);
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(child.kill());
    drop(child.wait());
    None
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn cleanup_stale_shared_daemon_files(temp_dir: &std::path::Path, uid: libc::uid_t, active_sock: &std::path::Path) {
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::UnixStream;

    let prefix = format!("computah-daemon-{uid}-");
    let Ok(entries) = std::fs::read_dir(temp_dir) else {
        return;
    };
    let mut locks = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == active_sock {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        if name.ends_with(".sock") {
            if std::fs::symlink_metadata(&path).ok().is_some_and(|m| m.file_type().is_socket())
                && UnixStream::connect(&path).is_err()
            {
                drop(std::fs::remove_file(&path));
            }
        } else if name.ends_with(".lock") {
            locks.push(path);
        }
    }
    for lock_path in locks {
        let sock_for_lock = lock_path.with_extension("sock");
        if sock_for_lock == active_sock || sock_for_lock.exists() {
            continue;
        }
        if let Ok(f) = OpenOptions::new().read(true).write(true).open(&lock_path) {
            // SAFETY: `f` is an open file descriptor owned by this block.
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                drop(std::fs::remove_file(&lock_path));
            }
        }
    }
}

// A detached, blocked writer must not hold Rust's shared stdout lock when main returns.
fn daemon_stdout() -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        io::stdout().as_fd().try_clone_to_owned().map(std::fs::File::from)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        io::stdout().as_handle().try_clone_to_owned().map(std::fs::File::from)
    }
}

#[cfg(unix)]
static SIGNAL_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
#[allow(unsafe_code)]
extern "C" fn handle_termination(_signal: libc::c_int) {
    use std::sync::atomic::Ordering;

    // SAFETY: Preserve thread-local errno across async signal delivery.
    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn __error() -> *mut libc::c_int;
    }
    #[cfg(target_os = "linux")]
    unsafe extern "C" {
        fn __errno_location() -> *mut libc::c_int;
    }

    #[cfg(target_os = "macos")]
    // SAFETY: `__error()` returns a valid pointer to this thread's `errno`.
    let saved_errno = unsafe { *__error() };
    #[cfg(target_os = "linux")]
    // SAFETY: `__errno_location()` returns a valid pointer to this thread's `errno`.
    let saved_errno = unsafe { *__errno_location() };

    let fd = SIGNAL_FD.swap(-1, Ordering::AcqRel);
    if fd >= 0 {
        // SAFETY: The descriptor is nonblocking and retained until process exit. `write` is
        // async-signal-safe and the single byte lives on this handler's stack.
        unsafe {
            let byte = 1_u8;
            while libc::write(fd, (&raw const byte).cast(), 1) < 0 {
                #[cfg(target_os = "macos")]
                let err = *__error();
                #[cfg(target_os = "linux")]
                let err = *__errno_location();
                #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                let err = 0;
                if err != libc::EINTR {
                    break;
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    // SAFETY: Restores this thread's saved `errno` before returning from the signal handler.
    unsafe {
        *__error() = saved_errno;
    }
    #[cfg(target_os = "linux")]
    // SAFETY: Restores this thread's saved `errno` before returning from the signal handler.
    unsafe {
        *__errno_location() = saved_errno;
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn unix_signals(daemon: bool) -> io::Result<Option<Box<dyn FnOnce() + Send>>> {
    use std::io::Read;
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::Ordering;

    // SAFETY: SIG_IGN is an allowed disposition for SIGPIPE.
    if unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) } == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    if !daemon {
        return Ok(None);
    }
    let (mut read_end, write_end) = UnixStream::pair()?;
    write_end.set_nonblocking(true)?;
    SIGNAL_FD.store(write_end.into_raw_fd(), Ordering::Relaxed);

    // SAFETY: sigaction is initialized before installation, with a C-ABI handler, valid mask,
    // and a valid termination signal. The kernel copies the disposition during sigaction.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handle_termination as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&raw mut action.sa_mask);
        for sig in [libc::SIGTERM, libc::SIGINT] {
            if libc::sigaction(sig, &raw const action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(Some(Box::new(move || {
        drop(read_end.read_exact(&mut [0]));
    })))
}

fn parse_cli_json_arg(rest: &[&str]) -> Result<serde_json::Value, String> {
    if rest.is_empty() {
        return Ok(serde_json::Value::Null);
    }
    if rest.len() == 2 && rest[0] == "--json" {
        return serde_json::from_str(rest[1]).map_err(|err| format!("invalid --json payload: {err}"));
    }
    Err("usage: computah [--self-test | --disclaim | <method> [--json <json>]]".to_string())
}
