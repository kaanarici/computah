//! `lumen-computer` CLI & long-running NDJSON stdio helper binary.
//!
//! Modes:
//! - `lumen-computer --self-test` -> prints snake_case `{ ok, platform, protocol_version: 1, ... }`
//! - `lumen-computer --disclaim [args...]` -> macOS in-place TCC self-disclaim (`POSIX_SPAWN_SETEXEC`)
//! - `lumen-computer <method> [--json <params>]` -> one-shot invoke (exits non-zero when `ok == false`)
//! - `lumen-computer` (no positional method) -> long-running NDJSON stdio command loop

use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;

use lumen_computer::lease::{AtomicFileJournal, NonReplayableJournal};
use lumen_computer::platform::{StartupEnv, create_native_driver};
use lumen_computer::{ComputerEngine, DEFAULT_IDLE_EXIT_SECS, NdjsonServer, ServerMessage};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Optional macOS in-place self-disclaim re-exec (`POSIX_SPAWN_SETEXEC`, preserves PID!).
    #[cfg(target_os = "macos")]
    if args.iter().any(|a| a == "--disclaim") {
        let forwarded: Vec<String> = args.into_iter().filter(|a| a != "--disclaim").collect();
        if let Err(err) = lumen_computer::platform::macos::disclaim::exec_self_disclaimed(&forwarded) {
            drop(writeln!(io::stderr(), "lumen-computer disclaim error: {err}"));
            return ExitCode::FAILURE;
        }
        return ExitCode::FAILURE;
    }

    let filtered: Vec<&str> = args.iter().map(String::as_str).filter(|a| *a != "--disclaim").collect();

    if matches!(filtered.first().copied(), Some("--help" | "-h")) {
        drop(writeln!(
            io::stdout(),
            "lumen-computer {}\n\nUsage:\n  lumen-computer                           Run NDJSON stdio driver daemon\n  lumen-computer --self-test               Print OS capabilities and permissions JSON\n  lumen-computer <method> [--json <obj>]   Run one RPC method and exit\n  lumen-computer --disclaim [args...]      macOS TCC self-disclaim re-exec\n\nMethods: health, self_test, displays, apps, windows, start, observe, screenshot, act, foreground, release_foreground, stop, shutdown",
            env!("CARGO_PKG_VERSION")
        ));
        return ExitCode::SUCCESS;
    }
    if matches!(filtered.first().copied(), Some("--version" | "-V")) {
        drop(writeln!(io::stdout(), "lumen-computer {}", env!("CARGO_PKG_VERSION")));
        return ExitCode::SUCCESS;
    }

    #[cfg(unix)]
    let wait_for_signal =
        match unix_signals(filtered.first().is_none_or(|arg| arg.starts_with('-') && *arg != "--self-test")) {
            Ok(waiter) => waiter,
            Err(err) => {
                drop(writeln!(io::stderr(), "lumen-computer signal setup error: {err}"));
                return ExitCode::FAILURE;
            }
        };
    #[cfg(not(unix))]
    let wait_for_signal = None;

    let env = StartupEnv::capture();
    let driver = create_native_driver(&env);
    let journal: Arc<dyn NonReplayableJournal> = Arc::new(AtomicFileJournal::new(env.resolve_journal_dir()));
    let engine = ComputerEngine::new(driver, journal);

    if filtered.first().copied() == Some("--self-test") {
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

    let idle_secs = env.idle_exit_secs.unwrap_or(DEFAULT_IDLE_EXIT_SECS);
    let server = NdjsonServer::new(engine).with_idle_exit_secs(idle_secs);

    // One-shot CLI mode: `lumen-computer <method> [--json <params>]`
    if let Some(&cmd) = filtered.first()
        && !cmd.starts_with('-')
    {
        let payload = match parse_cli_json_arg(&filtered[1..]) {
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
        drop(writeln!(io::stderr(), "lumen-computer stdio error: {err}"));
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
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
    Err("usage: lumen-computer [--self-test | --disclaim | <method> [--json <json>]]".to_string())
}
