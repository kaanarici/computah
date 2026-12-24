//! Regression tests for shared-daemon proxy termination on `SIGTERM`.

#[cfg(unix)]
mod common;

#[cfg(target_os = "macos")]
mod macos_proxy_sigterm {
    use std::io::{BufRead, BufReader, Write};
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use serde_json::Value;

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        /// Short, so the Unix domain socket path stays well below macOS's 104-byte sun_path limit.
        fn new(tag: &str) -> Result<Self, String> {
            let dir = PathBuf::from(format!("/tmp/c-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            Ok(Self(dir))
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }

    struct ProcessGuard {
        children: Vec<Child>,
        daemon_pid: Option<u32>,
    }

    impl ProcessGuard {
        /// The daemon behind the first proxy, which this guard then stops on drop.
        fn first_daemon_pid(&mut self) -> Result<u32, String> {
            let daemon_pid = daemon_pid_of(&mut self.children[0])?;
            let proxy_pid = self.children[0].id();
            if !computah::platform::macos::is_self_responsible() {
                assert_ne!(daemon_pid, proxy_pid, "expected the proxy to bridge to a separate shared daemon");
            }
            self.daemon_pid = (daemon_pid != proxy_pid).then_some(daemon_pid);
            Ok(daemon_pid)
        }
    }

    impl Drop for ProcessGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            for child in &mut self.children {
                if child.try_wait().ok().flatten().is_none() {
                    drop(child.kill());
                    drop(child.wait());
                }
            }
            if let Some(pid) = self.daemon_pid
                && let Ok(pid_i32) = i32::try_from(pid)
            {
                // SAFETY: `pid_i32` is the private test daemon PID returned by `health` under `TMPDIR`.
                unsafe {
                    libc::kill(pid_i32, libc::SIGTERM);
                }
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    // SAFETY: `kill(pid, 0)` only checks process existence.
                    if unsafe { libc::kill(pid_i32, 0) } != 0 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }

    fn spawn_proxy(tmp: &TempDirGuard, idle_exit_secs: &str) -> Result<Child, String> {
        Command::new(env!("CARGO_BIN_EXE_computah"))
            .env("TMPDIR", &tmp.0)
            .env("COMPUTAH_IDLE_EXIT_SECS", idle_exit_secs)
            .env_remove("COMPUTAH_SHARED_DAEMON")
            .env_remove("COMPUTAH_FOREGROUND_LOCK")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn computah: {e}"))
    }

    fn rpc(child: &mut Child, method: &str) -> Result<Value, String> {
        let stdin = child.stdin.as_mut().ok_or("missing child stdin")?;
        writeln!(stdin, r#"{{"request_id":"r1","method":"{method}","params":{{}}}}"#).map_err(|e| e.to_string())?;
        stdin.flush().map_err(|e| e.to_string())?;
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().ok_or("missing child stdout")?)
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        serde_json::from_str(&line).map_err(|e| format!("invalid {method} JSON {line:?}: {e}"))
    }

    fn daemon_pid_of(proxy: &mut Child) -> Result<u32, String> {
        let health = rpc(proxy, "health")?;
        assert_eq!(health["ok"], true);
        u32::try_from(health["result"]["pid"].as_u64().ok_or("missing daemon pid")?).map_err(|e| e.to_string())
    }

    #[test]
    #[allow(unsafe_code)]
    fn macos_shared_daemon_proxy_exits_on_sigterm_with_stdin_open() -> Result<(), String> {
        let tmp = TempDirGuard::new("pt")?;
        let mut procs = ProcessGuard { children: vec![spawn_proxy(&tmp, "30")?], daemon_pid: None };
        let daemon_pid = procs.first_daemon_pid()?;
        let proxy1_pid = procs.children[0].id();

        procs.children.push(spawn_proxy(&tmp, "30")?);
        let proxy2_daemon_pid = daemon_pid_of(&mut procs.children[1])?;
        if daemon_pid != proxy1_pid {
            assert_eq!(proxy2_daemon_pid, daemon_pid, "both proxies should share one daemon");
        }

        // Send SIGTERM to proxy 1 while keeping its stdin pipe open.
        let proxy1_i32 = i32::try_from(proxy1_pid).map_err(|e| e.to_string())?;
        // SAFETY: `proxy1_i32` is a live child process spawned by this test.
        if unsafe { libc::kill(proxy1_i32, libc::SIGTERM) } != 0 {
            return Err(format!("kill(SIGTERM) failed: {}", std::io::Error::last_os_error()));
        }

        let start = Instant::now();
        let deadline = start + Duration::from_secs(2);
        let status = loop {
            if let Some(st) = procs.children[0].try_wait().map_err(|e| e.to_string())? {
                break Some(st);
            }
            if Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };

        let Some(status) = status else {
            return Err(format!(
                "shared-daemon proxy (pid {proxy1_pid}, daemon {daemon_pid}) hung past 2s after SIGTERM with stdin open"
            ));
        };
        assert!(status.success(), "expected clean exit status on SIGTERM, got {status:?}");

        // Sibling proxy 2 must continue communicating with the shared daemon cleanly.
        assert_eq!(daemon_pid_of(&mut procs.children[1])?, proxy2_daemon_pid);

        // Close proxy 2 cleanly before RAII shuts down the private test daemon.
        drop(procs.children[1].stdin.take());
        drop(procs.children[1].wait());
        Ok(())
    }

    #[test]
    #[allow(unsafe_code)]
    fn macos_shared_daemon_exits_promptly_after_last_client_shutdown() -> Result<(), String> {
        let tmp = TempDirGuard::new("sh")?;
        let mut procs = ProcessGuard { children: vec![spawn_proxy(&tmp, "300")?], daemon_pid: None };
        let daemon_pid = procs.first_daemon_pid()?;

        assert_eq!(rpc(&mut procs.children[0], "shutdown")?["ok"], true);
        let mut child = procs.children.remove(0);
        drop(child.stdin.take());
        let status = child.wait().map_err(|e| e.to_string())?;
        assert!(status.success(), "proxy exited abnormally: {status:?}");

        let daemon_i32 = i32::try_from(daemon_pid).map_err(|e| e.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let exited = loop {
            // SAFETY: `kill(pid, 0)` checks liveness without sending a signal.
            if unsafe { libc::kill(daemon_i32, 0) } != 0 {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        assert!(exited, "shared daemon pid {daemon_pid} stayed alive >3s after last client shutdown");
        procs.daemon_pid = None;
        Ok(())
    }
}

#[cfg(unix)]
mod unix_daemon_watch_pid {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::common;
    use computah::{ComputerEngine, NdjsonServer};

    #[test]
    fn unix_socket_daemon_exits_when_watched_pid_dies() -> Result<(), String> {
        let mut watcher_target = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let watch_pid = watcher_target.id();
        let sock_path = std::env::temp_dir().join(format!("c-wp-{}-{watch_pid}.sock", std::process::id()));
        let daemon_sock = sock_path.clone();
        let server = NdjsonServer::new(ComputerEngine::new(common::HarnessDriver::new()))
            .with_idle_exit_secs(300)
            .with_watch_pid(watch_pid);
        let handle = std::thread::spawn(move || server.run_unix_socket_daemon(&daemon_sock, None));

        let wait_bind = Instant::now() + Duration::from_secs(2);
        while !sock_path.exists() && Instant::now() < wait_bind {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(sock_path.exists(), "socket did not bind");

        drop(watcher_target.kill());
        drop(watcher_target.wait());

        let deadline = Instant::now() + Duration::from_secs(3);
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(handle.is_finished(), "socket daemon lingered after watched pid {watch_pid} exited");
        handle.join().map_err(|_| "daemon panicked".to_string())?.map_err(|e| e.to_string())?;
        assert!(!sock_path.exists(), "socket file leaked after watched-pid exit");
        Ok(())
    }

    #[test]
    fn retiring_daemon_does_not_unlink_replacement_socket() -> Result<(), String> {
        use std::io::Write;
        use std::os::unix::net::{UnixListener, UnixStream};

        let sock_path = std::env::temp_dir().join(format!("c-ret-{}.sock", std::process::id()));
        drop(std::fs::remove_file(&sock_path));
        let daemon_sock = sock_path.clone();
        let server = NdjsonServer::new(ComputerEngine::new(common::HarnessDriver::new())).with_idle_exit_secs(1);
        let handle = std::thread::spawn(move || server.run_unix_socket_daemon(&daemon_sock, None));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !sock_path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        // Trigger fast retirement by sending `shutdown`, wait for unlink, bind a replacement listener
        // at the exact same pathname, and verify the retiring daemon's exit leaves it intact.
        {
            let mut client = UnixStream::connect(&sock_path).map_err(|e| e.to_string())?;
            writeln!(client, r#"{{"request_id":"s1","method":"shutdown","params":{{}}}}"#).map_err(|e| e.to_string())?;
        }
        let wait_unlink = Instant::now() + Duration::from_secs(3);
        while sock_path.exists() && Instant::now() < wait_unlink {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _replacement = UnixListener::bind(&sock_path).map_err(|e| e.to_string())?;
        handle.join().map_err(|_| "daemon panicked".to_string())?.map_err(|e| e.to_string())?;
        assert!(sock_path.exists(), "retiring daemon unlinked replacement socket on drop");
        drop(std::fs::remove_file(&sock_path));
        Ok(())
    }
}
