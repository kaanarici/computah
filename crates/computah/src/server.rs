//! NDJSON stdio protocol dispatcher for `computah`.
//!
//! Speaks the locked canonical NDJSON wire protocol matching `supervisor.ts`:
//! - Stdin: `{ "request_id": "req-1", "method": "<method>", "params": { ... } }`
//! - Stdout success: `{ "type": "result", "request_id": "req-1", "ok": true, "result": <value> }`
//! - Stdout error: `{ "type": "result", "request_id": "req-1", "ok": false, "error": { ... } }`
//! - Stdout async event: `{ "type": "event", "event": "foreground_ended" | "lease_stopped" | "window_changed" | "shutdown_ack", ... }`
//! - Stdout protocol error: `{ "type": "protocol_error", "message": "..." }`

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::driver::DriverError;
use crate::engine::ComputerEngine;
use crate::protocol::{
    ActRequest, AsyncEvent, CommandEnvelope, CreateDisplayRequest, DEFAULT_IDLE_EXIT_SECS, EndForegroundRequest,
    ForegroundRequest, HEARTBEAT_TIMEOUT_SECS, HealthReport, KeepaliveRequest, MAX_NDJSON_LINE_BYTES, ObserveRequest,
    PROTOCOL_VERSION, PreviewRequest, ProtocolError, ReadTextRequest, RemoveDisplayRequest, ServerMessage,
    ShutdownResponse, StartRequest, StopRequest, UpdatePermissionsRequest, UpdatePermissionsResponse, WatchRequest,
    WindowChange, WindowsRequest, canonical_command_name,
};
use crate::receipt::{RefusalCode, SettleStatus, Settlement};

const WORKER_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
const WRITER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(unix)]
const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(unix)]
const SHUTDOWN_IDLE_GRACE: Duration = Duration::from_millis(200);
const MAX_WATCHES_PER_CONNECTION: usize = 8;
const MAX_QUEUED_DATA_JOBS: usize = 16;
const MAX_QUEUED_DATA_REPLIES: usize = 4;
const MAX_QUEUED_CONTROL_REPLIES: usize = 256;
const RESERVED_CRITICAL_CONTROL_SLOTS: usize = 32;

// A slow socket must never block an OS callback. Coalesce by kind, so a stream of
// frames cannot crowd out a sheet, closure or focus change.
pub(crate) struct WindowSignals {
    // A relay can drain pending while an action is in flight. Retain just the latest
    // time per kind independently, including repeated damage of an already dirty frame.
    latest: Mutex<BTreeMap<WindowChange, Instant>>,
    changed: Condvar,
    pending: Mutex<Option<BTreeSet<WindowChange>>>,
    ready: Condvar,
}

impl WindowSignals {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            latest: Mutex::default(), changed: Condvar::new(),
            pending: Mutex::new(Some(BTreeSet::new())), ready: Condvar::new(),
        })
    }

    pub(crate) fn notify(&self, change: WindowChange) {
        if let Ok(mut latest) = self.latest.lock() {
            latest.insert(change, Instant::now());
            self.changed.notify_all();
        }
        if let Ok(mut pending) = self.pending.lock()
            && let Some(changes) = pending.as_mut()
            && changes.insert(change)
        {
            self.ready.notify_one();
        }
    }

    fn next(&self) -> Option<WindowChange> {
        let guard = self.pending.lock().ok()?;
        let mut pending = self.ready.wait_while(guard, |p| p.as_ref().is_some_and(BTreeSet::is_empty)).ok()?;
        pending.as_mut()?.pop_first()
    }
}

/// Borrow the caller's exact watch or own a short-lived registration. The native
/// handle lives on its worker so a slow attach or teardown cannot stall dispatch.
pub(crate) struct ActionWatch {
    signals: Result<Arc<WindowSignals>, Settlement>,
    _until_drop: Option<mpsc::Sender<()>>,
}

impl ActionWatch {
    pub(crate) fn arm(watches: Option<&Watches>, lease: &str, pid: u32, id: u64) -> Self {
        if let Some(active) = watches.and_then(|w| w.active.lock().ok())
            && let Some(watch) = active.get(lease).filter(|w| w.window_id == id)
        {
            return Self { signals: Ok(Arc::clone(&watch.signals)), _until_drop: None };
        }
        let start = Instant::now();
        let (ready, started) = mpsc::sync_channel(0);
        let (stop, stopped) = mpsc::channel();
        let worker = thread::Builder::new().name("computah-action-watch".into()).spawn(move || {
            let signals = WindowSignals::new();
            let Ok(_native) = signals.attach(pid, id) else { return };
            if ready.send(signals).is_ok() {
                let _closed = stopped.recv();
            }
        });
        let signals = match worker {
            Ok(_) => started.recv_timeout(Duration::from_millis(750)).map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => SettleStatus::TimedOut,
                mpsc::RecvTimeoutError::Disconnected => SettleStatus::Unavailable,
            }),
            Err(_) => Err(SettleStatus::Unavailable),
        };
        let signals = signals.map_err(|status| Settlement {
            status, changes: Vec::new(), waited_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
        Self { signals, _until_drop: Some(stop) }
    }

    pub(crate) fn finish(self, since: Instant, navigation: bool) -> Settlement {
        let signals = match self.signals {
            Ok(signals) => signals,
            Err(failure) => return failure,
        };
        // Opening a window can trail the first button repaint. Allow the existing
        // shortcut discovery horizon even if that first frame arrived immediately.
        let grace = if navigation { 500 } else { 150 };
        signals.settle(since, Duration::from_millis(grace), Duration::from_millis(1500))
    }
}

impl WindowSignals {
    fn settle(&self, since: Instant, grace: Duration, cap: Duration) -> Settlement {
        let start = Instant::now();
        let deadline = start + cap;
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        let status = loop {
            if latest.contains_key(&WindowChange::Closed) { break SettleStatus::Closed; }
            if latest.contains_key(&WindowChange::Unavailable) { break SettleStatus::Unavailable; }
            let now = Instant::now();
            if now >= deadline { break SettleStatus::TimedOut; }
            let last = latest.values().copied().max().unwrap_or(start);
            let quiet_at = (start + grace).max(last + Duration::from_millis(150));
            if now >= quiet_at { break SettleStatus::Quiet; }
            let wait = deadline.min(quiet_at) - now;
            latest = self.changed.wait_timeout(latest, wait).unwrap_or_else(|e| e.into_inner()).0;
        };
        let changes = latest.iter().filter_map(|(&kind, &time)| (time >= since).then_some(kind)).collect();
        Settlement { status, changes, waited_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX) }
    }
}

struct LiveWatch {
    window_id: u64,
    signals: Arc<WindowSignals>,
    relay: Option<thread::JoinHandle<()>>,
}

impl Drop for LiveWatch {
    fn drop(&mut self) {
        self.signals.pending.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.signals.ready.notify_one();
        if let Some(relay) = self.relay.take() {
            drop(relay.join());
        }
    }
}

type EventOutput = Arc<dyn Fn(AsyncEvent) + Send + Sync>;

/// A connection owns its registrations, even when other clients share the same daemon and PID.
pub(crate) struct Watches {
    active: Mutex<HashMap<String, LiveWatch>>,
    closed: AtomicBool,
    output: EventOutput,
}

impl Watches {
    fn new(output: EventOutput) -> Arc<Self> {
        Arc::new(Self { active: Mutex::default(), closed: AtomicBool::new(false), output })
    }

    fn remove(&self, lease_id: &str) {
        let removed = self.active.lock().unwrap_or_else(|e| e.into_inner()).remove(lease_id);
        drop(removed);
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let all = std::mem::take(&mut *self.active.lock().unwrap_or_else(|e| e.into_inner()));
        drop(all);
    }

    fn prune(&self, engine: &ComputerEngine) {
        let ids: Vec<_> = self.active.lock().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect();
        for lease_id in ids {
            if engine.keepalive(&KeepaliveRequest {
                lease_id: lease_id.clone(), generation: None, permission_fingerprint: None,
            }).is_err() {
                self.remove(&lease_id);
            }
        }
    }

    fn set(&self, engine: &ComputerEngine, req: WatchRequest, enable: bool) -> Result<bool, DriverError> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if !enable {
            if active.get(&req.lease_id).is_some_and(|w| w.window_id == req.window_id) {
                drop(active.remove(&req.lease_id));
            }
            return Ok(false);
        }
        active.retain(|_, w| w.relay.as_ref().is_some_and(|r| !r.is_finished()));
        if active.len() >= MAX_WATCHES_PER_CONNECTION && !active.contains_key(&req.lease_id) {
            return Err(DriverError::new("too many watched windows on this connection"));
        }
        drop(active);
        let lease = KeepaliveRequest {
            lease_id: req.lease_id.clone(), generation: req.generation, permission_fingerprint: req.permission_fingerprint,
        };
        engine.keepalive(&lease)?;
        if engine.permissions().screen_locked {
            return Err(DriverError::refused(RefusalCode::ScreenLocked, "cannot watch a window while locked"));
        }
        let window = engine.list_windows(&WindowsRequest {
            lease_id: Some(req.lease_id.clone()), ..WindowsRequest::default()
        })?.into_iter().find(|w| w.window_id == req.window_id && w.selectable)
            .ok_or_else(|| DriverError::refused(RefusalCode::WindowMoved, "watch requires a selectable leased window"))?;
        let signals = WindowSignals::new();
        let native = signals.attach(window.pid, req.window_id)?;
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::Acquire) {
            return Err(DriverError::new("connection closed during watch"));
        }
        engine.keepalive(&lease)?;
        drop(active.remove(&req.lease_id));
        let queue = Arc::clone(&signals);
        let output = Arc::clone(&self.output);
        let lease_id = req.lease_id.clone();
        let window_id = req.window_id;
        let relay = thread::Builder::new().name("computah-watch".into()).spawn(move || {
            let _native = native;
            while let Some(change) = queue.next() {
                output(AsyncEvent::WindowChanged { lease_id: lease_id.clone(), window_id, change });
                if matches!(change, WindowChange::Closed | WindowChange::Unavailable) {
                    break;
                }
            }
        }).map_err(|e| DriverError::new(e.to_string()))?;
        active.insert(req.lease_id, LiveWatch { window_id, signals, relay: Some(relay) });
        Ok(true)
    }
}

/// Stateful NDJSON command server driving a `ComputerEngine`.
pub struct NdjsonServer {
    engine: ComputerEngine,
    started_at: Instant,
    idle_exit_secs: u64,
    heartbeat_timeout_secs: u64,
    #[cfg(unix)]
    watch_pid: Option<u32>,
}

impl NdjsonServer {
    #[must_use]
    pub fn new(engine: ComputerEngine) -> Self {
        Self {
            engine,
            started_at: Instant::now(),
            idle_exit_secs: DEFAULT_IDLE_EXIT_SECS,
            heartbeat_timeout_secs: HEARTBEAT_TIMEOUT_SECS,
            #[cfg(unix)]
            watch_pid: None,
        }
    }

    #[cfg(unix)]
    #[must_use]
    pub fn with_watch_pid(mut self, pid: u32) -> Self {
        self.watch_pid = Some(pid);
        self
    }

    #[must_use]
    pub fn with_idle_exit_secs(mut self, secs: u64) -> Self {
        self.idle_exit_secs = secs;
        self
    }

    #[must_use]
    pub fn with_heartbeat_timeout_secs(mut self, secs: u64) -> Self {
        self.heartbeat_timeout_secs = secs;
        self
    }

    #[must_use]
    pub fn engine(&self) -> &ComputerEngine {
        &self.engine
    }

    /// Handle a single raw JSON line, returning `(response_message, should_exit)`.
    pub fn handle_line(&self, line: &str) -> (ServerMessage, bool) {
        let envelope = match parse_envelope(line) {
            Ok(env) => env,
            Err(message) => return (ServerMessage::ProtocolError { message }, false),
        };
        self.dispatch_request(envelope.request_id, &envelope.method, envelope.params)
    }

    /// Execute one canonical RPC request (shared between NDJSON loop and one-shot CLI mode).
    /// Returns `(ServerMessage, should_exit)`.
    pub fn dispatch_request(&self, request_id: String, raw_method: &str, params: Value) -> (ServerMessage, bool) {
        self.dispatch_with(&ValueSink(request_id), raw_method, params, None)
    }

    fn dispatch_with<S: ReplySink>(
        &self, sink: &S, raw_method: &str, params: Value, watches: Option<&Watches>,
    ) -> (S::Out, bool) {
        let method = canonical_command_name(raw_method);
        match method {
            "health" => {
                self.engine.touch_activity();
                (sink.ok(&self.build_health_report()), false)
            }
            "shutdown" => {
                self.engine.shutdown_all();
                (sink.ok(&ShutdownResponse { ok: true, shutdown: true }), true)
            }
            "status" => (sink.ok(&self.engine.status()), false),
            "displays" => (sink.result(self.engine.list_displays()), false),
            "create_display" => (
                sink.result(
                    parse_or_default::<CreateDisplayRequest>(params).and_then(|req| self.engine.create_display(&req)),
                ),
                false,
            ),
            "remove_display" => (
                sink.result(
                    parse_payload::<RemoveDisplayRequest>(params).and_then(|req| self.engine.remove_display(&req)),
                ),
                false,
            ),
            "apps" => (sink.result(self.engine.list_apps()), false),
            "windows" => (sink.result(parse_or_default::<WindowsRequest>(params).and_then(|req| self.engine.list_windows(&req))), false),
            "start" => (sink.result(parse_payload::<StartRequest>(params).and_then(|req| self.engine.start(&req))), false),
            "stop" => (sink.result(parse_payload::<StopRequest>(params).and_then(|req| self.engine.stop(&req))), false),
            "keepalive" => (sink.result(parse_payload::<KeepaliveRequest>(params).and_then(|req| self.engine.keepalive(&req))), false),
            "observe" => (sink.result(parse_payload::<ObserveRequest>(params).and_then(|req| self.engine.observe(&req))), false),
            "read_text" => (sink.result(parse_payload::<ReadTextRequest>(params).and_then(|req| self.engine.read_text(&req))), false),
            "act" => (sink.result(parse_payload::<ActRequest>(params).map(|req| self.engine.act_watched(&req, watches))), false),
            "preview" => (sink.result(parse_payload::<PreviewRequest>(params).and_then(|req| self.engine.preview(&req))), false),
            "foreground" => (sink.result(parse_payload::<ForegroundRequest>(params).and_then(|req| self.engine.foreground(&req))), false),
            "end_foreground" => (sink.result(parse_or_default::<EndForegroundRequest>(params).and_then(|req| self.engine.end_foreground(&req))), false),
            "update_permissions" => (
                sink.result(parse_payload::<UpdatePermissionsRequest>(params).map(|req| {
                    let revoked_leases = self
                        .engine
                        .update_permission_fingerprint(req.session_id.as_deref(), &req.permission_fingerprint);
                    if req.reset_user_stop {
                        if let Some(session_id) = &req.session_id {
                            self.engine.reset_user_stop_for_session(session_id);
                        } else {
                            self.engine.reset_all_user_stops();
                        }
                    }
                    UpdatePermissionsResponse { revoked_leases }
                })),
                false,
            ),
            unknown => (
                sink.protocol_err(ProtocolError {
                    code: "unknown_method".to_string(),
                    message: format!("unknown RPC method \"{unknown}\""),
                    refusal: None,
                }),
                false,
            ),
        }
    }

    fn dispatch_guarded(&self, env: CommandEnvelope, watches: &Watches) -> (Vec<u8>, bool) {
        let method = canonical_command_name(&env.method);
        let is_act = method == "act";
        match catch_driver_panic(|| {
            if matches!(method, "watch" | "unwatch") {
                let result = parse_payload(env.params).and_then(|req| watches.set(&self.engine, req, method == "watch"));
                return (BytesSink(&env.request_id).result(result), false);
            }
            let reply = self.dispatch_with(&BytesSink(&env.request_id), &env.method, env.params, Some(watches));
            if matches!(method, "stop" | "start" | "update_permissions") {
                watches.prune(&self.engine);
            }
            reply
        }) {
            Ok(response) => response,
            Err(mut err) => {
                if is_act {
                    err.message = format!("internal panic during act (delivery uncertain): {}", err.message);
                }
                let poisoned = self.engine.is_poisoned();
                (encode_err_line(&env.request_id, err), poisoned)
            }
        }
    }

    /// Run the live protocol over a caller-owned reader. An arbitrary blocking `BufRead` can only
    /// observe asynchronous shutdown after it returns from a read. The CLI uses `run_stdio_daemon`.
    pub fn run_stdio_live<R: BufRead, W: Write + Send + 'static>(self, mut reader: R, writer: W) -> io::Result<()> {
        self.run_live(writer, Arc::default(), |_: &LiveControl| read_bounded_line(&mut reader, MAX_NDJSON_LINE_BYTES))
    }

    /// Run with interruptible process stdin, even when the parent keeps the pipe open.
    /// The optional signal waiter must return after the process receives a termination signal.
    pub fn run_stdio_daemon<W: Write + Send + 'static>(
        self,
        writer: W,
        wait_for_signal: Option<Box<dyn FnOnce() + Send>>,
    ) -> io::Result<()> {
        self.run_interruptible(|| BufReader::new(io::stdin()), writer, wait_for_signal)
    }

    fn run_interruptible<R: BufRead, W: Write + Send + 'static>(
        self,
        input: impl FnOnce() -> R + Send + 'static,
        writer: W,
        wait_for_signal: Option<Box<dyn FnOnce() + Send>>,
    ) -> io::Result<()> {
        let control = Arc::new(LiveControl::default());
        if let Some(wait) = wait_for_signal {
            let control = Arc::clone(&control);
            thread::Builder::new().name("computah-signal".into()).spawn(move || {
                wait();
                control.request_stop(StopReason::Signal);
            })?;
        }
        let stdin_control = Arc::clone(&control);
        // A blocked process-stdin read owns no engine state and is deliberately not joined.
        thread::Builder::new().name("computah-stdin".into()).spawn(move || {
            let mut reader = input();
            while stdin_control.wait_for_input_slot() {
                let line = read_bounded_line(&mut reader, MAX_NDJSON_LINE_BYTES);
                let done = matches!(line, Ok(BoundedLine::Eof) | Err(_));
                let mut state = stdin_control.lock();
                if state.stop.is_some() {
                    return;
                }
                state.input = Some(line);
                stdin_control.changed.notify_all();
                if done {
                    return;
                }
            }
        })?;
        self.run_live(writer, control, LiveControl::read_input)
    }

    fn run_live<W: Write + Send + 'static>(
        self,
        writer: W,
        control: Arc<LiveControl>,
        mut read: impl FnMut(&LiveControl) -> io::Result<BoundedLine>,
    ) -> io::Result<()> {
        let server = Arc::new(self);
        let output = Arc::new(WriterQueue::default());
        let writer_queue = Arc::clone(&output);
        let writer_control = Arc::clone(&control);
        let writer_done = Arc::new(Completion::default());
        let on_writer_exit = NotifyOnDrop(Arc::clone(&writer_done));
        let writer_handle = thread::Builder::new().name("computah-writer".into()).spawn(move || {
            let _done = on_writer_exit;
            let mut writer = writer;
            let result = catch_driver_panic(|| writer_queue.write_frames(&mut writer))
                .map_err(|err| io::Error::other(err.message))
                .and_then(std::convert::identity);
            if result.is_err() {
                writer_queue.broken.store(true, Ordering::Release);
                writer_queue.close();
                writer_control.request_stop(StopReason::WriterFailed);
            }
            result
        })?;

        let sink_queue = Arc::clone(&output);
        let watch_queue = Arc::clone(&output);
        let watches = Watches::new(Arc::new(move |event| watch_queue.push_change(encode_event_line(&event))));
        let worker_watches = Arc::clone(&watches);
        let sink_watches = Arc::clone(&watches);
        server.engine.set_event_sink(Arc::new(move |event| {
            if let AsyncEvent::LeaseStopped { lease_id, .. } = &event {
                sink_watches.remove(lease_id);
            }
            sink_queue.push_critical_event(encode_event_line(&event));
        }));

        let (data_tx, data_rx) = mpsc::sync_channel::<DataPlaneJob>(MAX_QUEUED_DATA_JOBS);
        let worker_server = Arc::clone(&server);
        let worker_output = Arc::clone(&output);
        let worker_done = Arc::new(Completion::default());
        let on_worker_exit = NotifyOnDrop(Arc::clone(&worker_done));
        let worker_handle = thread::Builder::new().name("computah-worker".into()).spawn(move || {
            let _done = on_worker_exit;
            while let Ok(job) = data_rx.recv() {
                if !worker_output.wait_for_data_slot(&job.in_flight.0.shutting_down) {
                    worker_output.push_control(encode_err_line(
                        &job.envelope.request_id,
                        DriverError::refused(RefusalCode::LeaseRevoked, "helper shutting down"),
                    ));
                    continue;
                }
                let (encoded, poisoned) = worker_server.dispatch_guarded(job.envelope, &worker_watches);
                worker_output.push_data(encoded);
                if poisoned {
                    job.in_flight.0.request_stop(StopReason::InputFinished);
                    break;
                }
            }
        });

        let monitor_control = Arc::clone(&control);
        let monitor_server = Arc::clone(&server);
        let monitor_done = Arc::new(Completion::default());
        let on_monitor_exit = NotifyOnDrop(Arc::clone(&monitor_done));
        let monitor = thread::Builder::new().name("computah-monitor".into()).spawn(move || {
            let _done = on_monitor_exit;
            monitor_server.monitor(&monitor_control);
        });

        let input_result = (|| -> io::Result<Option<String>> {
            let worker_error = match (&worker_handle, &monitor) {
                (Err(err), _) | (_, Err(err)) => Some(err),
                _ => None,
            };
            if let Some(err) = worker_error {
                return Err(io::Error::new(err.kind(), err.to_string()));
            }
            while !control.shutting_down.load(Ordering::Acquire) {
                let input = read(&control)?;
                if control.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                let env = match input {
                    BoundedLine::Eof => break,
                    BoundedLine::TooLong => Err(format!("NDJSON line exceeds {MAX_NDJSON_LINE_BYTES}-byte limit")),
                    BoundedLine::InvalidUtf8 => Err("NDJSON line is not valid UTF-8".to_string()),
                    BoundedLine::Line(line) if line.trim().is_empty() => continue,
                    BoundedLine::Line(line) => parse_envelope(&line),
                };
                let env = match env {
                    Ok(env) => env,
                    Err(err) => {
                        output.push_control(encode_protocol_error_line(&err));
                        continue;
                    }
                };

                let method = canonical_command_name(&env.method);
                let data_plane = is_data_plane_method(method);
                // Admission and the idle predicate use the same mutex, including the count bump.
                let state = control.lock();
                if state.stop.is_some() {
                    break;
                }
                server.engine.touch_activity();
                let in_flight = data_plane.then(|| InFlightJob::new(Arc::clone(&control)));
                control.changed.notify_all();
                drop(state);

                if let Some(in_flight) = in_flight {
                    let job = DataPlaneJob { envelope: env, in_flight };
                    if let Err(err) = data_tx.try_send(job) {
                        let (job, message) = match err {
                            mpsc::TrySendError::Full(job) => (job, "data-plane worker queue full"),
                            mpsc::TrySendError::Disconnected(job) => (job, "data-plane worker channel closed"),
                        };
                        output.push_control(encode_err_line(&job.envelope.request_id, DriverError::new(message)));
                    }
                } else if method == "shutdown" {
                    return Ok(Some(env.request_id));
                } else {
                    let (encoded, should_exit) = server.dispatch_guarded(env, &watches);
                    output.push_control(encoded);
                    if should_exit {
                        break;
                    }
                }
            }
            Ok(None)
        })();

        // On clean stdin EOF (no signal, idle timeout, writer failure, or explicit `shutdown`),
        // drain already-queued data-plane jobs before tearing down the engine so piped requests
        // (`echo '...' | computah`) never race EOF against queued work. On explicit shutdown or
        // external stop, revoke fences immediately without waiting behind a blocked stdout pipe.
        drop(data_tx);
        let clean_eof = matches!(&input_result, Ok(None)) && !control.shutting_down.load(Ordering::Acquire);
        let (stop, cleanup, worker_result) = if clean_eof {
            let worker_result = worker_handle.and_then(|handle| worker_done.join(handle, WORKER_JOIN_TIMEOUT, "worker"));
            let stop = control.request_stop(StopReason::InputFinished);
            output.wake();
            let cleanup = catch_driver_panic(|| server.engine.shutdown_all());
            (stop, cleanup, worker_result)
        } else {
            let stop = control.request_stop(StopReason::InputFinished);
            output.wake();
            let cleanup = catch_driver_panic(|| server.engine.shutdown_all());
            let worker_result = worker_handle.and_then(|handle| worker_done.join(handle, WORKER_JOIN_TIMEOUT, "worker"));
            (stop, cleanup, worker_result)
        };
        match &input_result {
            Ok(Some(id)) => {
                let reply = match (&cleanup, &worker_result) {
                    (Err(err), _) => encode_err_line(id, err.clone()),
                    (_, Err(err)) => encode_err_line(id, DriverError::new(err.to_string())),
                    _ => encode_ok_line(id, &ShutdownResponse { ok: true, shutdown: true }),
                };
                // Enqueue the shutdown reply in the data lane AFTER the worker has stopped so it
                // is strictly emitted after every already-completed data-plane receipt.
                output.push_data(reply);
            }
            Ok(None)
                if matches!(stop, StopReason::Idle | StopReason::Signal)
                    && cleanup.is_ok()
                    && worker_result.is_ok() =>
            {
                output.push_data(encode_event_line(&AsyncEvent::ShutdownAck));
            }
            _ => {}
        }
        watches.close();
        output.close();
        let writer_result = writer_done.join(writer_handle, WRITER_JOIN_TIMEOUT, "writer").inspect_err(|_| {
            output.broken.store(true, Ordering::Release);
            output.close();
        })?;
        writer_result?;
        input_result?;
        cleanup.map_err(|err| io::Error::other(err.message))?;
        monitor.and_then(|handle| monitor_done.join(handle, WORKER_JOIN_TIMEOUT, "monitor"))?;
        worker_result
    }

    fn monitor(&self, control: &LiveControl) {
        let heartbeat = Duration::from_secs(self.heartbeat_timeout_secs.max(1));
        let idle_limit = (self.idle_exit_secs > 0).then(|| Duration::from_secs(self.idle_exit_secs));
        let mut state = control.lock();
        while state.stop.is_none() {
            let (active_leases, foreground) = self.engine.idle_state();
            let in_flight = control.in_flight_data_jobs.load(Ordering::Acquire);
            let elapsed = self.engine.last_activity().elapsed();
            let mut wait = Duration::from_secs(if foreground { 1 } else { 10 });
            if let Some(limit) = idle_limit.filter(|_| active_leases == 0 && in_flight == 0) {
                if elapsed >= limit {
                    control.set_stop(&mut state, StopReason::Idle);
                    return;
                }
                wait = wait.min(limit.saturating_sub(elapsed));
            }
            (state, _) = control.changed.wait_timeout(state, wait).unwrap_or_else(|err| err.into_inner());
            if state.stop.is_none() && self.engine.last_activity().elapsed() >= heartbeat {
                drop(state);
                let _ = self.engine.check_heartbeat_timeout(heartbeat);
                state = control.lock();
            }
        }
    }

    fn build_health_report(&self) -> HealthReport {
        let active_leases = self.engine.active_lease_count();
        let uptime_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        HealthReport {
            ok: true,
            protocol_version: PROTOCOL_VERSION,
            pid: std::process::id(),
            uptime_ms,
            active_leases,
            idle: active_leases == 0,
            permissions: self.engine.permissions(),
        }
    }

    /// Run a multi-client NDJSON Unix domain socket daemon sharing this `ComputerEngine`.
    ///
    /// Every connected client gets isolated per-connection lease ownership and async push events.
    /// `shutdown` or EOF from one client releases ONLY that client's leases without disturbing
    /// sibling clients. When zero clients and zero leases remain for `idle_exit_secs`, the daemon
    /// removes its socket file and exits cleanly.
    #[cfg(unix)]
    pub fn run_unix_socket_daemon(
        self,
        socket_path: &std::path::Path,
        wait_for_signal: Option<Box<dyn FnOnce() + Send>>,
    ) -> io::Result<()> {
        use std::collections::{HashMap, HashSet};
        use std::net::Shutdown;
        use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
        use std::os::unix::net::{UnixListener, UnixStream};

        if let Ok(meta) = std::fs::symlink_metadata(socket_path) {
            if !meta.file_type().is_socket() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("refusing to remove non-socket path {}", socket_path.display()),
                ));
            }
            if UnixStream::connect(socket_path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("computah daemon already listening at {}", socket_path.display()),
                ));
            }
            std::fs::remove_file(socket_path)?;
        }
        let listener = UnixListener::bind(socket_path)?;
        drop(std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600)));
        listener.set_nonblocking(true)?;

        struct SocketCleanup<'a> {
            path: &'a std::path::Path,
            identity: Option<(u64, u64)>,
            armed: bool,
        }
        impl SocketCleanup<'_> {
            fn unlink_if_owned(&mut self) {
                if !self.armed {
                    return;
                }
                self.armed = false;
                let same = match (self.identity, std::fs::symlink_metadata(self.path).ok()) {
                    (Some((dev, ino)), Some(m)) => m.dev() == dev && m.ino() == ino,
                    (None, Some(_)) => true,
                    _ => false,
                };
                if same {
                    drop(std::fs::remove_file(self.path));
                }
            }
        }
        impl Drop for SocketCleanup<'_> {
            fn drop(&mut self) {
                self.unlink_if_owned();
            }
        }
        let socket_identity = std::fs::symlink_metadata(socket_path).ok().map(|m| (m.dev(), m.ino()));
        let mut socket_guard = SocketCleanup { path: socket_path, identity: socket_identity, armed: true };

        let server = Arc::new(self);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let active_clients = Arc::new(AtomicUsize::new(0));
        let next_conn_id = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let client_streams: Arc<Mutex<HashMap<u64, UnixStream>>> = Arc::new(Mutex::new(HashMap::new()));
        let shutdown_all_clients = |streams: &Mutex<HashMap<u64, UnixStream>>| {
            if let Ok(guard) = streams.lock() {
                for s in guard.values() {
                    drop(s.shutdown(Shutdown::Both));
                }
            }
        };

        if let Some(wait) = wait_for_signal {
            let stop = Arc::clone(&stop_flag);
            let streams = Arc::clone(&client_streams);
            thread::Builder::new().name("computah-sock-signal".into()).spawn(move || {
                wait();
                stop.store(true, Ordering::Release);
                if let Ok(guard) = streams.lock() {
                    for s in guard.values() {
                        drop(s.shutdown(Shutdown::Both));
                    }
                }
            })?;
        }

        let idle_limit = (server.idle_exit_secs > 0).then(|| Duration::from_secs(server.idle_exit_secs));
        let heartbeat = Duration::from_secs(server.heartbeat_timeout_secs.max(1));
        let mut last_heartbeat_check = Instant::now();
        let mut last_idle_check = Instant::now();

        let mut retiring = false;
        let spawn_client = |stream: UnixStream| {
            drop(stream.set_nonblocking(false));
            server.engine.touch_activity();
            shutdown_requested.store(false, Ordering::Release);
            let conn_id = next_conn_id.fetch_add(1, Ordering::Relaxed);
            let registered_stream = stream.try_clone().ok();
            let srv = Arc::clone(&server);
            let clients = Arc::clone(&active_clients);
            let daemon_stop = Arc::clone(&stop_flag);
            let shut_req = Arc::clone(&shutdown_requested);
            let streams_map = Arc::clone(&client_streams);
            active_clients.fetch_add(1, Ordering::AcqRel);
            if let Some(s_clone) = registered_stream
                && let Ok(mut g) = client_streams.lock()
            {
                g.insert(conn_id, s_clone);
            }
            let spawned = thread::Builder::new().name("computah-sock-client".into()).spawn(move || {
                struct ClientCountGuard {
                    clients: Arc<AtomicUsize>,
                    streams: Arc<Mutex<HashMap<u64, UnixStream>>>,
                    conn_id: u64,
                }
                impl Drop for ClientCountGuard {
                    fn drop(&mut self) {
                        if let Ok(mut g) = self.streams.lock() {
                            g.remove(&self.conn_id);
                        }
                        self.clients.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                let _count_guard = ClientCountGuard { clients, streams: streams_map, conn_id };
                let owned_leases = Arc::new(Mutex::new((HashSet::<String>::new(), false)));
                let owned_displays = Arc::new(Mutex::new(HashSet::<u32>::new()));
                let Ok(writer_stream) = stream.try_clone() else {
                    return;
                };
                drop(writer_stream.set_write_timeout(Some(SOCKET_WRITE_TIMEOUT)));
                let write_lock = Arc::new(Mutex::new(writer_stream));
                let sink_leases = Arc::clone(&owned_leases);
                let sink_writer = Arc::clone(&write_lock);
                let send: EventOutput = Arc::new(move |event| {
                    let frame = encode_event_line(&event);
                    if let Ok(mut w) = sink_writer.lock()
                        && write_encoded_line(&mut *w, &frame).is_err()
                    {
                        drop(w.shutdown(std::net::Shutdown::Write));
                    }
                });
                let watches = Watches::new(Arc::clone(&send));
                let worker_watches = Arc::clone(&watches);
                let sink_watches = Arc::clone(&watches);
                let sink_id = srv.engine.add_event_sink(Arc::new(move |event| {
                    let relevant = match &event {
                        AsyncEvent::ForegroundEnded { lease_id, .. } | AsyncEvent::LeaseStopped { lease_id, .. } => {
                            sink_leases.lock().ok().is_some_and(|g| g.0.contains(lease_id))
                        }
                        AsyncEvent::WindowChanged { .. } => false, // delivered directly on the owning connection
                        AsyncEvent::ShutdownAck => true,
                    };
                    if !relevant {
                        return;
                    }
                    if let AsyncEvent::LeaseStopped { lease_id, .. } = &event {
                        sink_watches.remove(lease_id);
                    }
                    send(event);
                }));

                let (data_tx, data_rx) = mpsc::sync_channel::<CommandEnvelope>(MAX_QUEUED_DATA_JOBS);
                let (worker_done_tx, worker_done_rx) = mpsc::channel::<()>();
                let worker_srv = Arc::clone(&srv);
                let worker_leases = Arc::clone(&owned_leases);
                let worker_writer = Arc::clone(&write_lock);
                let worker_stop = Arc::clone(&daemon_stop);
                let worker_handle = thread::Builder::new().name("computah-sock-worker".into()).spawn(move || {
                    struct DoneSignal(mpsc::Sender<()>);
                    impl Drop for DoneSignal {
                        fn drop(&mut self) {
                            let _ = self.0.send(()).ok();
                        }
                    }
                    let _done = DoneSignal(worker_done_tx);
                    while let Ok(env) = data_rx.recv() {
                        if worker_stop.load(Ordering::Acquire) || worker_leases.lock().ok().is_some_and(|g| g.1) {
                            break;
                        }
                        let method = canonical_command_name(&env.method);
                        if let Err(err) = check_socket_lease_ownership(method, &env.params, &worker_leases) {
                            let frame = encode_err_frame(&env.request_id, err);
                            if worker_writer.lock().ok().is_none_or(|mut w| write_encoded_line(&mut *w, &frame).is_err()) {
                                break;
                            }
                            continue;
                        }
                        let track_start = method == "start";
                        let (frame, poisoned) = worker_srv.dispatch_guarded(env, &worker_watches);
                        if track_start
                            && let Ok(parsed) = serde_json::from_slice::<Value>(&frame)
                            && parsed.get("ok").and_then(Value::as_bool) == Some(true)
                            && let Some(lid) = parsed
                                .get("result")
                                .and_then(|r| r.get("lease_id"))
                                .and_then(Value::as_str)
                        {
                            let late_after_close = worker_leases.lock().ok().is_none_or(|mut g| {
                                if g.1 {
                                    true
                                } else {
                                    g.0.insert(lid.to_string());
                                    false
                                }
                            });
                            if late_after_close {
                                drop(worker_srv.engine.stop(&StopRequest {
                                    lease_id: lid.to_string(),
                                    user_initiated: false,
                                    reason: Some("client_disconnected".to_string()),
                                }));
                                break;
                            }
                        }
                        if worker_writer.lock().ok().is_none_or(|mut w| write_encoded_line(&mut *w, &frame).is_err()) {
                            break;
                        }
                        if poisoned {
                            worker_stop.store(true, Ordering::Release);
                            break;
                        }
                    }
                });

                let mut reader = BufReader::new(stream);
                let mut shutdown_req_id: Option<String> = None;
                loop {
                    if daemon_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let line = match read_bounded_line(&mut reader, MAX_NDJSON_LINE_BYTES) {
                        Ok(BoundedLine::Eof) | Err(_) => break,
                        Ok(BoundedLine::TooLong) => {
                            let frame = encode_protocol_error_line(&format!(
                                "NDJSON line exceeds {MAX_NDJSON_LINE_BYTES}-byte limit"
                            ));
                            if write_lock.lock().ok().is_none_or(|mut w| write_encoded_line(&mut *w, &frame).is_err()) {
                                break;
                            }
                            continue;
                        }
                        Ok(BoundedLine::InvalidUtf8) => {
                            let frame = encode_protocol_error_line("NDJSON line is not valid UTF-8");
                            if write_lock.lock().ok().is_none_or(|mut w| write_encoded_line(&mut *w, &frame).is_err()) {
                                break;
                            }
                            continue;
                        }
                        Ok(BoundedLine::Line(line)) if line.trim().is_empty() => continue,
                        Ok(BoundedLine::Line(line)) => line,
                    };
                    let mut env = match parse_envelope(&line) {
                        Ok(env) => env,
                        Err(err) => {
                            let frame = encode_protocol_error_line(&err);
                            if write_lock.lock().ok().is_none_or(|mut w| write_encoded_line(&mut *w, &frame).is_err()) {
                                break;
                            }
                            continue;
                        }
                    };
                    srv.engine.touch_activity();
                    let method = canonical_command_name(&env.method);
                    if (method == "start" || method == "update_permissions")
                        && let Some(obj) = env.params.as_object_mut()
                    {
                        let raw_sess = obj
                            .get("session_id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("default");
                        obj.insert("session_id".to_string(), Value::String(format!("conn-{conn_id}:{raw_sess}")));
                    }
                    if method == "shutdown" {
                        shut_req.store(true, Ordering::Release);
                        close_and_release_owned_leases(&srv.engine, &owned_leases);
                        release_owned_displays(&srv.engine, &owned_displays);
                        shutdown_req_id = Some(env.request_id);
                        break;
                    }
                    if is_data_plane_method(method) {
                        if let Err(err) = data_tx.try_send(env) {
                            let (env, message) = match err {
                                mpsc::TrySendError::Full(e) => (e, "data-plane worker queue full"),
                                mpsc::TrySendError::Disconnected(e) => (e, "data-plane worker channel closed"),
                            };
                            let frame = encode_err_line(&env.request_id, DriverError::new(message));
                            if write_lock.lock().ok().is_none_or(|mut w| write_encoded_line(&mut *w, &frame).is_err()) {
                                break;
                            }
                        }
                        continue;
                    }
                    if let Err(err) = check_socket_lease_ownership(method, &env.params, &owned_leases) {
                        let frame = encode_err_frame(&env.request_id, err);
                        if write_lock.lock().ok().is_none_or(|mut w| write_encoded_line(&mut *w, &frame).is_err()) {
                            break;
                        }
                        continue;
                    }
                    if method == "remove_display"
                        && let Some(req_did) = env
                            .params
                            .get("display_id")
                            .and_then(Value::as_u64)
                            .and_then(|id| u32::try_from(id).ok())
                        && !owned_displays.lock().ok().is_some_and(|g| g.contains(&req_did))
                    {
                        let frame = encode_err_frame(
                            &env.request_id,
                            ProtocolError {
                                code: "display_not_owned".to_string(),
                                message: format!("virtual display {req_did} does not belong to this daemon connection"),
                                refusal: Some(crate::receipt::RefusalCode::InvalidAction),
                            },
                        );
                        if write_lock.lock().ok().is_none_or(|mut w| write_encoded_line(&mut *w, &frame).is_err()) {
                            break;
                        }
                        continue;
                    }
                    let track_create_display = method == "create_display";
                    let track_stop_id = (method == "stop")
                        .then(|| env.params.get("lease_id").and_then(Value::as_str).map(str::to_string))
                        .flatten();
                    let track_remove_display = (method == "remove_display")
                        .then(|| {
                            env.params
                                .get("display_id")
                                .and_then(Value::as_u64)
                                .and_then(|id| u32::try_from(id).ok())
                        })
                        .flatten();
                    let (frame, poisoned) = srv.dispatch_guarded(env, &watches);
                    if let Some(lid) = track_stop_id
                        && let Ok(mut g) = owned_leases.lock()
                    {
                        g.0.remove(&lid);
                    } else if track_create_display
                        && let Ok(parsed) = serde_json::from_slice::<Value>(&frame)
                        && parsed.get("ok").and_then(Value::as_bool) == Some(true)
                        && let Some(did) = parsed
                            .get("result")
                            .and_then(|r| r.get("display"))
                            .and_then(|d| d.get("display_id"))
                            .and_then(Value::as_u64)
                            .and_then(|id| u32::try_from(id).ok())
                        && let Ok(mut g) = owned_displays.lock()
                    {
                        g.insert(did);
                    } else if let Some(did) = track_remove_display
                        && let Ok(mut g) = owned_displays.lock()
                    {
                        g.remove(&did);
                    }
                    if write_lock.lock().ok().is_none_or(|mut w| write_encoded_line(&mut *w, &frame).is_err()) {
                        break;
                    }
                    if poisoned {
                        daemon_stop.store(true, Ordering::Release);
                        break;
                    }
                }

                // Mark connection closed and release this client's leases & displays first, then
                // give its worker a bounded drain without disturbing healthy sibling clients.
                srv.engine.remove_event_sink(sink_id);
                watches.close();
                close_and_release_owned_leases(&srv.engine, &owned_leases);
                release_owned_displays(&srv.engine, &owned_displays);
                drop(data_tx);
                if let Ok(handle) = worker_handle
                    && worker_done_rx.recv_timeout(WORKER_JOIN_TIMEOUT).is_ok()
                {
                    drop(handle.join());
                }
                if let Some(req_id) = shutdown_req_id {
                    let frame = encode_ok_line(&req_id, &ShutdownResponse { ok: true, shutdown: true });
                    if let Ok(mut w) = write_lock.lock() {
                        drop(write_encoded_line(&mut *w, &frame));
                    }
                }
                if let Ok(w) = write_lock.lock() {
                    drop(w.shutdown(Shutdown::Both));
                }
                close_and_release_owned_leases(&srv.engine, &owned_leases);
                release_owned_displays(&srv.engine, &owned_displays);
            });
            if spawned.is_err() {
                if let Ok(mut g) = client_streams.lock() {
                    g.remove(&conn_id);
                }
                active_clients.fetch_sub(1, Ordering::AcqRel);
            }
        };

        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if !verify_peer_uid(&stream) {
                        drop(stream);
                        continue;
                    }
                    spawn_client(stream);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if last_heartbeat_check.elapsed() >= Duration::from_secs(1) {
                        last_heartbeat_check = Instant::now();
                        if server.engine.last_activity().elapsed() >= heartbeat {
                            let _ = server.engine.check_heartbeat_timeout(heartbeat);
                        }
                    }
                    if last_idle_check.elapsed() >= Duration::from_millis(100) {
                        last_idle_check = Instant::now();
                        let (active_leases, _) = server.engine.idle_state();
                        if active_clients.load(Ordering::Acquire) == 0 && active_leases == 0 {
                            if retiring {
                                break;
                            }
                            let parent_gone = server.watch_pid.is_some_and(watched_pid_gone);
                            let elapsed = server.engine.last_activity().elapsed();
                            let fast_shutdown = idle_limit.is_some()
                                && shutdown_requested.load(Ordering::Acquire)
                                && elapsed >= SHUTDOWN_IDLE_GRACE;
                            let idle_expired = idle_limit.is_some_and(|limit| elapsed >= limit);
                            if parent_gone || fast_shutdown || idle_expired {
                                // Unlink socket first (and disarm drop guard) so no new clients
                                // connect and a replacement daemon's socket is never deleted later.
                                socket_guard.unlink_if_owned();
                                retiring = true;
                                while let Ok((stream, _)) = listener.accept() {
                                    if verify_peer_uid(&stream) {
                                        spawn_client(stream);
                                    }
                                }
                                if active_clients.load(Ordering::Acquire) == 0 {
                                    break;
                                }
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(err) => return Err(err),
            }
        }

        shutdown_all_clients(&client_streams);
        drop(catch_driver_panic(|| server.engine.shutdown_all()));
        Ok(())
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn watched_pid_gone(pid: u32) -> bool {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    if pid_i32 <= 1 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` checks process existence without delivering a signal.
    let rc = unsafe { libc::kill(pid_i32, 0) };
    rc == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn verify_peer_uid(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: `getuid()` is always safe and side-effect-free.
    let my_uid = unsafe { libc::getuid() };
    #[cfg(target_os = "macos")]
    {
        let mut euid: libc::uid_t = 0;
        let mut egid: libc::gid_t = 0;
        // SAFETY: `stream` is a valid connected Unix domain socket fd and output pointers are valid.
        unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) == 0 && euid == my_uid }
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `stream` is a valid connected Unix socket fd and `cred`/`len` match `SO_PEERCRED`.
        unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut cred).cast(),
                &mut len,
            ) == 0
                && cred.uid == my_uid
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (stream, my_uid);
        true
    }
}

#[cfg(unix)]
fn check_socket_lease_ownership(
    method: &str,
    params: &Value,
    owned_leases: &Mutex<(std::collections::HashSet<String>, bool)>,
) -> Result<(), ProtocolError> {
    if method == "end_foreground" {
        let req_lid = params.get("lease_id").and_then(Value::as_str).unwrap_or("");
        if req_lid.is_empty() || !owned_leases.lock().ok().is_some_and(|g| g.0.contains(req_lid)) {
            let message = if req_lid.is_empty() {
                "end_foreground requires an owned lease_id in shared daemon mode".to_string()
            } else {
                format!("lease \"{req_lid}\" does not belong to this daemon connection")
            };
            return Err(ProtocolError {
                code: "lease_not_owned".to_string(),
                message,
                refusal: Some(RefusalCode::LeaseRevoked),
            });
        }
        return Ok(());
    }
    if matches!(
        method,
        "observe" | "act" | "preview" | "foreground" | "windows" | "keepalive" | "stop" | "read_text" | "watch" | "unwatch"
    ) && let Some(req_lid) = params.get("lease_id").and_then(Value::as_str)
        && !owned_leases.lock().ok().is_some_and(|g| g.0.contains(req_lid))
    {
        return Err(ProtocolError {
            code: "lease_not_owned".to_string(),
            message: format!("lease \"{req_lid}\" does not belong to this daemon connection"),
            refusal: Some(RefusalCode::LeaseRevoked),
        });
    }
    Ok(())
}

#[cfg(unix)]
fn close_and_release_owned_leases(engine: &ComputerEngine, owned: &Mutex<(std::collections::HashSet<String>, bool)>) {
    let ids: Vec<String> = owned
        .lock()
        .ok()
        .map(|mut g| {
            g.1 = true;
            g.0.drain().collect()
        })
        .unwrap_or_default();
    for lease_id in ids {
        drop(engine.stop(&StopRequest {
            lease_id,
            user_initiated: false,
            reason: Some("client_disconnected".to_string()),
        }));
    }
}

#[cfg(unix)]
fn release_owned_displays(engine: &ComputerEngine, owned: &Mutex<std::collections::HashSet<u32>>) {
    let ids: Vec<u32> = owned.lock().ok().map(|mut g| g.drain().collect()).unwrap_or_default();
    for display_id in ids {
        drop(engine.remove_display(&RemoveDisplayRequest { display_id }));
    }
}

/// Bridge process `stdin`/`stdout` transparently to an already-connected Unix domain socket daemon.
///
/// When `wait_for_signal` fires (e.g. `SIGTERM` or `SIGINT`), shuts down the socket connection so
/// the proxy exits promptly even while `stdin` stays open, releasing only this client's leases on
/// the shared daemon without disturbing sibling clients.
#[cfg(unix)]
pub fn proxy_stdio_to_unix_socket(
    stream: std::os::unix::net::UnixStream,
    wait_for_signal: Option<Box<dyn FnOnce() + Send>>,
) -> io::Result<()> {
    proxy_stdio_to_unix_socket_with_io(stream, io::stdin(), io::stdout(), wait_for_signal)
}

#[cfg(unix)]
fn proxy_stdio_to_unix_socket_with_io<R, W>(
    stream: std::os::unix::net::UnixStream,
    stdin: R,
    mut stdout: W,
    wait_for_signal: Option<Box<dyn FnOnce() + Send>>,
) -> io::Result<()>
where
    R: io::Read + Send + 'static,
    W: io::Write,
{
    use std::net::Shutdown;

    let mut sock_write = stream.try_clone()?;
    let signal_stream = wait_for_signal.as_ref().map(|_| stream.try_clone()).transpose()?;
    let sock_read = stream;
    let signal_handle = match (wait_for_signal, signal_stream) {
        (Some(wait), Some(sig_stream)) => {
            Some(thread::Builder::new().name("computah-proxy-signal".into()).spawn(move || {
                wait();
                drop(sig_stream.shutdown(Shutdown::Both));
            })?)
        }
        _ => None,
    };
    let stdin_handle = thread::Builder::new().name("computah-proxy-in".into()).spawn(move || {
        let mut reader = BufReader::new(stdin);
        let mut buf = String::new();
        loop {
            buf.clear();
            match reader.read_line(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if sock_write.write_all(buf.as_bytes()).is_err() || sock_write.flush().is_err() {
                        break;
                    }
                }
            }
        }
        drop(sock_write.shutdown(Shutdown::Write));
    })?;

    let mut reader = BufReader::new(sock_read);
    let mut buf = String::new();
    loop {
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if stdout.write_all(buf.as_bytes()).is_err() || stdout.flush().is_err() {
                    break;
                }
            }
        }
    }
    drop(reader.into_inner().shutdown(Shutdown::Both));
    drop(stdin_handle);
    drop(signal_handle);
    Ok(())
}

enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
    InvalidUtf8,
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let cap = u64::try_from(max_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let read = reader.by_ref().take(cap).read_until(b'\n', &mut buf)?;
    if read == 0 {
        return Ok(BoundedLine::Eof);
    }
    let has_newline = buf.ends_with(b"\n");
    let content_len = if has_newline { buf.len().saturating_sub(1) } else { buf.len() };
    if content_len > max_bytes {
        drop(buf);
        if !has_newline {
            drain_until_newline(reader)?;
        }
        return Ok(BoundedLine::TooLong);
    }
    match String::from_utf8(buf) {
        Ok(line) => Ok(BoundedLine::Line(line)),
        Err(_) => Ok(BoundedLine::InvalidUtf8),
    }
}

fn drain_until_newline<R: BufRead>(reader: &mut R) -> io::Result<()> {
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            return Ok(());
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            return Ok(());
        }
        let len = avail.len();
        reader.consume(len);
    }
}

#[derive(Clone, Copy)]
enum StopReason {
    InputFinished,
    WriterFailed,
    Idle,
    Signal,
}

#[derive(Default)]
struct LiveState {
    stop: Option<StopReason>,
    input: Option<io::Result<BoundedLine>>,
}

#[derive(Default)]
struct LiveControl {
    state: Mutex<LiveState>,
    changed: Condvar,
    shutting_down: AtomicBool,
    in_flight_data_jobs: AtomicUsize,
}

impl LiveControl {
    fn lock(&self) -> std::sync::MutexGuard<'_, LiveState> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn set_stop(&self, state: &mut LiveState, reason: StopReason) -> StopReason {
        let reason = *state.stop.get_or_insert(reason);
        self.shutting_down.store(true, Ordering::Release);
        self.changed.notify_all();
        reason
    }

    fn request_stop(&self, reason: StopReason) -> StopReason {
        self.set_stop(&mut self.lock(), reason)
    }

    fn wait_for_input_slot(&self) -> bool {
        let state = self
            .changed
            .wait_while(self.lock(), |s| s.stop.is_none() && s.input.is_some())
            .unwrap_or_else(|err| err.into_inner());
        state.stop.is_none()
    }

    fn read_input(&self) -> io::Result<BoundedLine> {
        let mut state = self
            .changed
            .wait_while(self.lock(), |s| s.stop.is_none() && s.input.is_none())
            .unwrap_or_else(|err| err.into_inner());
        if state.stop.is_some() {
            return Ok(BoundedLine::Eof);
        }
        let line = state.input.take().unwrap_or(Ok(BoundedLine::Eof));
        self.changed.notify_all();
        line
    }
}

struct InFlightJob(Arc<LiveControl>);

impl InFlightJob {
    fn new(control: Arc<LiveControl>) -> Self {
        control.in_flight_data_jobs.fetch_add(1, Ordering::AcqRel);
        Self(control)
    }
}

impl Drop for InFlightJob {
    fn drop(&mut self) {
        let _state = self.0.lock();
        self.0.in_flight_data_jobs.fetch_sub(1, Ordering::AcqRel);
        self.0.changed.notify_all();
    }
}

struct DataPlaneJob {
    envelope: CommandEnvelope,
    in_flight: InFlightJob,
}

#[derive(Default)]
struct Completion {
    done: Mutex<bool>,
    changed: Condvar,
}

impl Completion {
    fn join<T>(&self, thread: thread::JoinHandle<T>, timeout: Duration, name: &str) -> io::Result<T> {
        let done = self.done.lock().unwrap_or_else(|err| err.into_inner());
        let (done, _) =
            self.changed.wait_timeout_while(done, timeout, |done| !*done).unwrap_or_else(|err| err.into_inner());
        if !*done {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("helper {name} did not stop within {timeout:?}"),
            ));
        }
        drop(done);
        thread.join().map_err(|_| io::Error::other(format!("helper {name} panicked")))
    }
}

struct NotifyOnDrop(Arc<Completion>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        *self.0.done.lock().unwrap_or_else(|err| err.into_inner()) = true;
        self.0.changed.notify_all();
    }
}

#[derive(Default)]
struct Frames {
    closed: bool,
    control: VecDeque<Vec<u8>>,
    data: VecDeque<Vec<u8>>,
}

#[derive(Default)]
struct WriterQueue {
    frames: Mutex<Frames>,
    changed: Condvar,
    broken: AtomicBool,
}

impl WriterQueue {
    fn lock(&self) -> std::sync::MutexGuard<'_, Frames> {
        self.frames.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn push_control(&self, frame: Vec<u8>) {
        self.push_control_inner(frame, false);
    }

    // At most one pending hint per kind/window. Never let repeated frames fill the RPC queue.
    fn push_change(&self, frame: Vec<u8>) {
        let mut frames = self.lock();
        if !frames.closed && frames.control.len() < MAX_QUEUED_CONTROL_REPLIES / 2
            && !frames.control.contains(&frame)
        {
            frames.control.push_back(frame);
            self.changed.notify_all();
        }
    }

    fn push_critical_event(&self, frame: Vec<u8>) {
        self.push_control_inner(frame, true);
    }

    fn push_control_inner(&self, frame: Vec<u8>, critical: bool) {
        let mut frames = self.lock();
        if frames.closed || self.broken.load(Ordering::Acquire) {
            return;
        }
        let soft_cap = MAX_QUEUED_CONTROL_REPLIES.saturating_sub(RESERVED_CRITICAL_CONTROL_SLOTS);
        if critical {
            if frames.control.len() >= MAX_QUEUED_CONTROL_REPLIES {
                // Evict oldest frame so critical stop/foreground-ended events never OOM or drop.
                frames.control.pop_front();
            }
            frames.control.push_back(frame);
            self.changed.notify_all();
        } else if frames.control.len() < soft_cap {
            frames.control.push_back(frame);
            self.changed.notify_all();
        }
    }

    // Only the data worker produces data replies. Once it sees a slot, no other producer can
    // take it. Backpressure stops new native work before dispatch, not after losing its receipt.
    fn wait_for_data_slot(&self, shutting_down: &AtomicBool) -> bool {
        let frames = self
            .changed
            .wait_while(self.lock(), |q| {
                !q.closed && !shutting_down.load(Ordering::Acquire) && q.data.len() >= MAX_QUEUED_DATA_REPLIES
            })
            .unwrap_or_else(|err| err.into_inner());
        !frames.closed && !shutting_down.load(Ordering::Acquire)
    }

    fn push_data(&self, frame: Vec<u8>) {
        let mut frames = self.lock();
        if !frames.closed && !self.broken.load(Ordering::Acquire) {
            frames.data.push_back(frame);
            self.changed.notify_all();
        }
    }

    fn wake(&self) {
        let _frames = self.lock();
        self.changed.notify_all();
    }

    fn close(&self) {
        let mut frames = self.lock();
        frames.closed = true;
        if self.broken.load(Ordering::Acquire) {
            frames.control.clear();
            frames.data.clear();
        }
        self.changed.notify_all();
    }

    fn write_frames(&self, writer: &mut impl Write) -> io::Result<()> {
        loop {
            let frame = {
                let mut frames = self
                    .changed
                    .wait_while(self.lock(), |q| !q.closed && q.control.is_empty() && q.data.is_empty())
                    .unwrap_or_else(|err| err.into_inner());
                let frame = frames.control.pop_front().or_else(|| frames.data.pop_front());
                self.changed.notify_all();
                frame
            };
            let Some(frame) = frame else { return Ok(()) };
            write_encoded_line(writer, &frame)?;
        }
    }
}

fn catch_driver_panic<T>(dispatch: impl FnOnce() -> T) -> Result<T, DriverError> {
    catch_unwind(AssertUnwindSafe(dispatch)).map_err(|payload| {
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        DriverError::new(format!("internal panic in helper: {message}"))
    })
}

/// Returns `true` for blocking desktop I/O methods dispatched on the FIFO data-plane worker.
/// Control-plane methods (`health`, `status`, `keepalive`, `stop`, `end_foreground`,
/// `update_permissions`, `shutdown`) execute immediately on the stdin reader thread.
fn is_data_plane_method(canonical_method: &str) -> bool {
    matches!(canonical_method, "apps" | "windows" | "watch" | "unwatch" | "start" | "observe" | "act" | "preview" | "foreground")
}

fn parse_envelope(line: &str) -> Result<CommandEnvelope, String> {
    let trimmed = line.trim();
    let envelope: CommandEnvelope =
        serde_json::from_str(trimmed).map_err(|err| format!("invalid NDJSON command envelope: {err}"))?;
    if envelope.request_id.trim().is_empty() || envelope.method.trim().is_empty() {
        return Err("NDJSON request requires non-empty request_id and method".to_string());
    }
    Ok(envelope)
}

#[derive(Serialize)]
struct OkResultFrame<'a, T: Serialize> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    request_id: &'a str,
    ok: bool,
    result: &'a T,
}

#[derive(Serialize)]
struct ErrResultFrame<'a> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    request_id: &'a str,
    ok: bool,
    error: ProtocolError,
}

#[derive(Serialize)]
struct ProtocolErrorFrame<'a> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    message: &'a str,
}

#[derive(Serialize)]
struct EventFrame<'a> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    #[serde(flatten)]
    event: &'a AsyncEvent,
}

const FALLBACK_SERIALIZE_ERR_LINE: &[u8] = b"{\"type\":\"protocol_error\",\"message\":\"serialize failed\"}\n";

fn encode_json_line<T: Serialize>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut buf = Vec::with_capacity(256);
    serde_json::to_writer(&mut buf, value)?;
    buf.push(b'\n');
    Ok(buf)
}

fn encode_ok_line<T: Serialize>(request_id: &str, value: &T) -> Vec<u8> {
    let frame = OkResultFrame { frame_type: "result", request_id, ok: true, result: value };
    match encode_json_line(&frame) {
        Ok(bytes) => bytes,
        Err(err) => encode_err_frame(
            request_id,
            ProtocolError {
                code: "encode_error".to_string(),
                message: format!("failed to serialize response: {err}"),
                refusal: None,
            },
        ),
    }
}

fn encode_err_frame(request_id: &str, error: ProtocolError) -> Vec<u8> {
    let frame = ErrResultFrame { frame_type: "result", request_id, ok: false, error };
    encode_json_line(&frame).unwrap_or_else(|_| FALLBACK_SERIALIZE_ERR_LINE.to_vec())
}

trait ReplySink {
    type Out;
    fn ok<T: Serialize>(&self, value: &T) -> Self::Out;
    fn err(&self, err: DriverError) -> Self::Out;
    fn protocol_err(&self, error: ProtocolError) -> Self::Out;
    fn result<T: Serialize>(&self, res: Result<T, DriverError>) -> Self::Out {
        match res {
            Ok(v) => self.ok(&v),
            Err(err) => self.err(err),
        }
    }
}

struct ValueSink(String);
impl ReplySink for ValueSink {
    type Out = ServerMessage;
    fn ok<T: Serialize>(&self, value: &T) -> ServerMessage {
        ok_result(self.0.clone(), value)
    }
    fn err(&self, err: DriverError) -> ServerMessage {
        err_result(self.0.clone(), err)
    }
    fn protocol_err(&self, error: ProtocolError) -> ServerMessage {
        ServerMessage::Result { request_id: self.0.clone(), ok: false, result: None, error: Some(error) }
    }
}

struct BytesSink<'a>(&'a str);
impl ReplySink for BytesSink<'_> {
    type Out = Vec<u8>;
    fn ok<T: Serialize>(&self, value: &T) -> Vec<u8> {
        encode_ok_line(self.0, value)
    }
    fn err(&self, err: DriverError) -> Vec<u8> {
        encode_err_line(self.0, err)
    }
    fn protocol_err(&self, error: ProtocolError) -> Vec<u8> {
        encode_err_frame(self.0, error)
    }
}

fn encode_err_line(request_id: &str, err: DriverError) -> Vec<u8> {
    encode_err_frame(request_id, driver_error_to_protocol(err))
}

fn encode_protocol_error_line(message: &str) -> Vec<u8> {
    let frame = ProtocolErrorFrame { frame_type: "protocol_error", message };
    encode_json_line(&frame).unwrap_or_else(|_| FALLBACK_SERIALIZE_ERR_LINE.to_vec())
}

fn encode_event_line(event: &AsyncEvent) -> Vec<u8> {
    let frame = EventFrame { frame_type: "event", event };
    encode_json_line(&frame).unwrap_or_else(|_| FALLBACK_SERIALIZE_ERR_LINE.to_vec())
}

fn write_encoded_line<W: Write>(writer: &mut W, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(bytes)?;
    writer.flush()
}

fn parse_payload<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, DriverError> {
    serde_json::from_value(params).map_err(|err| DriverError::new(format!("invalid command params: {err}")))
}

fn parse_or_default<T: serde::de::DeserializeOwned + Default>(params: Value) -> Result<T, DriverError> {
    if params.is_null() {
        return Ok(T::default());
    }
    parse_payload(params)
}

fn driver_error_to_protocol(err: DriverError) -> ProtocolError {
    let code = match err.refusal {
        Some(r) => serde_json::to_value(r)
            .ok()
            .and_then(|v| v.as_str().map(ToString::to_string))
            .unwrap_or_else(|| "refused".to_string()),
        None => "driver_error".to_string(),
    };
    ProtocolError { code, message: err.message, refusal: err.refusal }
}

fn ok_result<T: Serialize>(request_id: String, value: T) -> ServerMessage {
    match serde_json::to_value(value) {
        Ok(result) => ServerMessage::Result { request_id, ok: true, result: Some(result), error: None },
        Err(err) => ServerMessage::Result {
            request_id,
            ok: false,
            result: None,
            error: Some(ProtocolError {
                code: "encode_error".to_string(),
                message: format!("failed to serialize response: {err}"),
                refusal: None,
            }),
        },
    }
}

fn err_result(request_id: String, err: DriverError) -> ServerMessage {
    ServerMessage::Result { request_id, ok: false, result: None, error: Some(driver_error_to_protocol(err)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::{ActionContext, SurfaceDriver};
    use crate::protocol::{AppInfo, CapturedImage, PermissionStatus, PlatformCapabilities, Rect, RootKind, WindowInfo};
    use crate::receipt::{ActionEffect, RefusalCode};
    use crate::tree::{AxFlags, AxNode, AxTree};

    #[test]
    fn action_activity_survives_coalescing_and_relay_drain() {
        let signals = WindowSignals::new();
        signals.notify(WindowChange::Title);
        signals.notify(WindowChange::Frame);
        let since = Instant::now();
        signals.notify(WindowChange::Frame);
        signals.notify(WindowChange::Modal);
        assert_eq!(signals.next(), Some(WindowChange::Modal));
        let result = signals.settle(since, Duration::ZERO, Duration::from_secs(2));
        assert_eq!(result.status, SettleStatus::Quiet);
        assert_eq!(result.changes, [WindowChange::Modal, WindowChange::Frame]);
        assert!(result.waited_ms >= 145);
        assert_eq!(signals.next(), Some(WindowChange::Title));
        assert_eq!(signals.next(), Some(WindowChange::Frame));
    }

    #[test]
    fn deadline_and_terminal_events_cannot_be_quiet() {
        let signals = WindowSignals::new();
        let since = Instant::now();
        signals.notify(WindowChange::Frame);
        let observe = || signals.settle(since, Duration::from_secs(1), Duration::from_millis(5)).status;
        assert_eq!(observe(), SettleStatus::TimedOut);
        signals.notify(WindowChange::Unavailable);
        assert_eq!(observe(), SettleStatus::Unavailable);
        signals.notify(WindowChange::Closed);
        assert_eq!(observe(), SettleStatus::Closed);
    }

    struct BlockingActionDriver {
        entered: Arc<(Mutex<bool>, Condvar)>,
        unblocked_by_fence: Arc<AtomicBool>,
        panic_in_apps: AtomicBool,
        panic_in_permissions: AtomicBool,
        apps_probe: Option<Box<dyn Fn() + Send + Sync>>,
        stopped: Option<mpsc::Sender<String>>,
        large_capture: bool,
    }

    impl BlockingActionDriver {
        fn new() -> Self {
            Self {
                entered: Arc::new((Mutex::new(false), Condvar::new())),
                unblocked_by_fence: Arc::new(AtomicBool::new(false)),
                panic_in_apps: AtomicBool::new(false),
                panic_in_permissions: AtomicBool::new(false),
                apps_probe: None,
                stopped: None,
                large_capture: false,
            }
        }
    }

    impl SurfaceDriver for BlockingActionDriver {
        fn platform_name(&self) -> &'static str {
            "mock"
        }

        fn minimum_os(&self) -> &'static str {
            "1.0"
        }

        fn supported_os(&self) -> bool {
            true
        }

        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                platform: "mock".to_string(),
                os_version: "1.0".to_string(),
                background_semantic_ax: true,
                background_input_routing: true,
                foreground_input_lock: true,
                occlusion_proof_capture: true,
                human_activity_yield: true,
                binary_signature_pinning: true,
                self_disclaim_available: false,
                optional_spi_focus_preserve: true,
                optional_spi_window_location: true,
            }
        }

        fn permissions(&self) -> PermissionStatus {
            assert!(!self.panic_in_permissions.swap(false, Ordering::AcqRel), "permission panic");
            PermissionStatus {
                accessibility_trusted: true,
                screen_recording_trusted: true,
                input_monitoring_trusted: true,
                screen_locked: false,
                secure_input_active: false,
                responsible_self: true,
            }
        }

        fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError> {
            assert!(!self.panic_in_apps.swap(false, Ordering::AcqRel), "test driver panic");
            if let Some(probe) = &self.apps_probe {
                probe();
            }
            Ok(vec![
                AppInfo {
                    app_id: "com.example.slow".to_string(),
                    name: "SlowApp".to_string(),
                    pid: 4242,
                    bundle_path: None,
                    code_identity: Some("team:com.example.slow:abc".to_string()),
                    active: false,
                    hidden: false,
                },
                AppInfo {
                    app_id: "com.example.other".to_string(),
                    name: "OtherApp".to_string(),
                    pid: 4243,
                    bundle_path: None,
                    code_identity: None,
                    active: false,
                    hidden: false,
                },
            ])
        }

        fn list_windows(&self, _pid: Option<u32>) -> Result<Vec<WindowInfo>, DriverError> {
            Ok(vec![WindowInfo {
                window_id: 77,
                pid: 4242,
                title: "Main".to_string(),
                bounds: Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 },
                focused: true,
                selectable: true,
                minimized: false,
                off_space: false,
                on_screen: true,
                layer: 0,
            }])
        }

        fn window_bounds(&self, _pid: u32, _window_id: u64) -> Result<Option<Rect>, DriverError> {
            Ok(Some(Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 }))
        }

        fn verify_app_identity(&self, _app: &AppInfo) -> Result<(), RefusalCode> {
            Ok(())
        }

        fn human_interacted_since(&self, _pid: u32, _window_id: u64, _since_epoch_ms: u64) -> bool {
            false
        }

        fn observe_tree(
            &self,
            _pid: u32,
            _window_id: Option<u64>,
            _whole: bool,
            _max_chars: usize,
            _snapshot_slot: &str,
        ) -> Result<AxTree, DriverError> {
            Ok(AxTree {
                root_kind: RootKind::Window,
                window_id: 77,
                title: "Main".to_string(),
                bounds: Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 },
                nodes: vec![AxNode {
                    id: 1,
                    parent_id: None,
                    depth: 0,
                    role: "AXButton".to_string(),
                    label: "Go".to_string(),
                    value: None,
                    value_total_chars: None,
                    bounds: Some(Rect { x: 100.0, y: 100.0, width: 80.0, height: 30.0 }),
                    flags: AxFlags { enabled: true, ..AxFlags::default() },
                    shortcut: None,
                    secondary_actions: Vec::new(),
                    children: Vec::new(),
                }],
                focused_id: None,
                traversal_complete: true,
                incomplete_reason: None,
            })
        }

        fn capture_window(&self, _pid: u32, _window_id: u64, _max_side: u32) -> Result<CapturedImage, DriverError> {
            if !self.large_capture {
                return Err(DriverError::new("unused"));
            }
            Ok(CapturedImage {
                data_url: format!("data:image/jpeg;base64,{}", "a".repeat(2 * 1024 * 1024)),
                width: 800,
                height: 600,
                scale_x: 1.0,
                scale_y: 1.0,
                window_id: 77,
                captured_bounds: Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 },
                capture_backend: None,
                frame_hash: None,
                unchanged: false,
            })
        }

        fn on_lease_stopped(&self, lease_id: &str) {
            if let Some(tx) = &self.stopped {
                drop(tx.send(lease_id.to_string()));
            }
        }

        fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect {
            if let Ok(mut guard) = self.entered.0.lock() {
                *guard = true;
                self.entered.1.notify_all();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Err(refused) = ctx.fence.check() {
                    self.unblocked_by_fence.store(true, Ordering::Release);
                    return refused;
                }
                thread::sleep(Duration::from_millis(5));
            }
            ActionEffect::unverifiable("timed out waiting for fence")
        }

        fn enter_foreground(&self, _foreground_id: &str, _reason: &str) -> Result<(), DriverError> {
            Ok(())
        }

        fn leave_foreground(&self, _foreground_id: &str) {}
    }

    struct ChannelBufReader {
        rx: mpsc::Receiver<Vec<u8>>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl ChannelBufReader {
        fn new(rx: mpsc::Receiver<Vec<u8>>) -> Self {
            Self { rx, buf: Vec::new(), pos: 0 }
        }
    }

    impl Read for ChannelBufReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let avail = self.fill_buf()?;
            if avail.is_empty() {
                return Ok(0);
            }
            let n = avail.len().min(out.len());
            out[..n].copy_from_slice(&avail[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl BufRead for ChannelBufReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            while self.pos >= self.buf.len() {
                match self.rx.recv() {
                    Ok(chunk) => {
                        self.buf = chunk;
                        self.pos = 0;
                    }
                    Err(_) => return Ok(&[]),
                }
            }
            Ok(&self.buf[self.pos..])
        }

        fn consume(&mut self, amt: usize) {
            self.pos = (self.pos + amt).min(self.buf.len());
        }
    }

    struct ChannelLineWriter {
        tx: mpsc::Sender<String>,
        pending: Vec<u8>,
    }

    impl ChannelLineWriter {
        fn new(tx: mpsc::Sender<String>) -> Self {
            Self { tx, pending: Vec::new() }
        }
    }

    impl Write for ChannelLineWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.pending.extend_from_slice(buf);
            while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = self.pending.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line_bytes).trim().to_string();
                drop(self.tx.send(line));
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct GatedWriter {
        inner: ChannelLineWriter,
        gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    }

    impl Write for GatedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.len() >= 1024 * 1024
                && let Some((entered, release)) = self.gate.take()
            {
                let _sent = entered.send(());
                release.recv().map_err(|err| io::Error::other(err.to_string()))?;
            }
            self.inner.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    fn send_request(input: &mpsc::Sender<Vec<u8>>, id: &str, method: &str, params: Value) -> Result<(), String> {
        let env = serde_json::json!({"request_id": id, "method": method, "params": params});
        input.send(format!("{env}\n").into_bytes()).map_err(|e| e.to_string())
    }

    fn receive_response(output: &mpsc::Receiver<String>) -> Result<Value, String> {
        let line = output.recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?;
        serde_json::from_str(&line).map_err(|e| e.to_string())
    }

    fn start_mock_lease(engine: &ComputerEngine, app_id: &str) -> Result<String, String> {
        let req = parse_payload(serde_json::json!({"app_id": app_id, "window_id": 77})).map_err(|e| e.message)?;
        engine.start(&req).map(|res| res.lease_id).map_err(|e| e.message)
    }

    #[test]
    fn stopped_pipe_does_not_serialize_stop_shutdown_or_events_behind_data() -> Result<(), String> {
        let (stopped_tx, stopped_rx) = mpsc::channel();
        let (apps_tx, apps_rx) = mpsc::channel();
        let driver = BlockingActionDriver {
            large_capture: true,
            stopped: Some(stopped_tx),
            apps_probe: Some(Box::new(move || {
                let _sent = apps_tx.send(());
            })),
            ..BlockingActionDriver::new()
        };
        let engine = ComputerEngine::new(Arc::new(driver));
        let foreground_lease = start_mock_lease(&engine, "com.example.slow")?;
        let shutdown_lease = start_mock_lease(&engine, "com.example.other")?;
        for _ in 0..2 {
            apps_rx.recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?;
        }
        engine
            .foreground(
                &parse_payload(serde_json::json!({
                    "lease_id": foreground_lease, "reason": "test"
                }))
                .map_err(|e| e.message)?,
            )
            .map_err(|e| e.message)?;

        let (input, rx) = mpsc::channel();
        let (tx, output) = mpsc::channel();
        let (entered, blocked) = mpsc::channel();
        let (unblock, gate) = mpsc::channel();
        let handle = thread::spawn(move || {
            NdjsonServer::new(engine).with_idle_exit_secs(0).run_stdio_live(
                ChannelBufReader::new(rx),
                GatedWriter { inner: ChannelLineWriter::new(tx), gate: Some((entered, gate)) },
            )
        });
        send_request(&input, "preview", "preview", serde_json::json!({"lease_id": foreground_lease}))?;
        blocked.recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?;

        // The second apps call entering the worker proves the first is already queued for stdout.
        send_request(&input, "queued-data", "apps", Value::Null)?;
        send_request(&input, "more-data", "apps", Value::Null)?;
        for _ in 0..2 {
            apps_rx.recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?;
        }
        send_request(&input, "stop", "stop", serde_json::json!({"lease_id": foreground_lease}))?;
        assert_eq!(stopped_rx.recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?, foreground_lease);
        send_request(&input, "shutdown", "shutdown", Value::Null)?;
        assert_eq!(stopped_rx.recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?, shutdown_lease);
        unblock.send(()).map_err(|e| e.to_string())?;

        assert_eq!(receive_response(&output)?["request_id"], "preview");
        assert_eq!(receive_response(&output)?["event"], "foreground_ended");
        let stop = receive_response(&output)?;
        assert_eq!(stop["request_id"], "stop");
        assert_eq!(stop["result"]["stopped"], true);
        let mut data = Vec::new();
        let mut shutdown_seen = false;
        for _ in 0..3 {
            let reply = receive_response(&output)?;
            if reply["request_id"] == "shutdown" {
                assert_eq!(reply["ok"], true);
                shutdown_seen = true;
            } else {
                data.push(reply["request_id"].clone());
            }
        }
        assert!(shutdown_seen);
        assert_eq!(data, ["queued-data", "more-data"]);
        handle.join().map_err(|_| "server panicked".to_string())?.map_err(|e| e.to_string())
    }

    #[test]
    fn shutdown_returns_on_timeout_even_when_stdout_never_unblocks() -> Result<(), String> {
        let driver = BlockingActionDriver { large_capture: true, ..BlockingActionDriver::new() };
        let engine = ComputerEngine::new(Arc::new(driver));
        let lease = start_mock_lease(&engine, "com.example.slow")?;
        let (input, rx) = mpsc::channel();
        let (tx, _output) = mpsc::channel();
        let (entered, blocked) = mpsc::channel();
        let (unblock, gate) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let handle = thread::spawn(move || {
            let res = NdjsonServer::new(engine).with_idle_exit_secs(0).run_stdio_live(
                ChannelBufReader::new(rx),
                GatedWriter { inner: ChannelLineWriter::new(tx), gate: Some((entered, gate)) },
            );
            drop(finished.send(res));
        });
        send_request(&input, "preview", "preview", serde_json::json!({"lease_id": lease}))?;
        blocked.recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?;
        send_request(&input, "shutdown", "shutdown", Value::Null)?;
        let err = result
            .recv_timeout(WRITER_JOIN_TIMEOUT + Duration::from_secs(2))
            .map_err(|e| e.to_string())?
            .err()
            .ok_or("wedged writer reported success")?;
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("writer"));
        drop(unblock);
        handle.join().map_err(|_| "server panicked".to_string())
    }

    #[test]
    fn writer_broken_pipe_revokes_lease_with_input_open() -> Result<(), String> {
        struct BrokenPipe;
        impl Write for BrokenPipe {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (stopped_tx, stopped_rx) = mpsc::channel();
        let driver = BlockingActionDriver { stopped: Some(stopped_tx), ..BlockingActionDriver::new() };
        let engine = ComputerEngine::new(Arc::new(driver));
        let lease = start_mock_lease(&engine, "com.example.slow")?;
        let (input, rx) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let handle = thread::spawn(move || {
            let res = NdjsonServer::new(engine).with_idle_exit_secs(0).run_interruptible(
                || ChannelBufReader::new(rx),
                BrokenPipe,
                None,
            );
            drop(finished.send(res));
        });
        send_request(&input, "health", "health", Value::Null)?;
        assert_eq!(stopped_rx.recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?, lease);
        let err = result
            .recv_timeout(Duration::from_secs(2))
            .map_err(|e| e.to_string())?
            .err()
            .ok_or("expected broken pipe")?;
        handle.join().map_err(|_| "server panicked".to_string())?;
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        drop(input);
        Ok(())
    }

    #[test]
    fn idle_exit_waits_for_lease_free_data_job_then_exits_with_stdin_open() -> Result<(), String> {
        let (entered, blocked) = mpsc::channel();
        let (unblock, gate) = mpsc::channel();
        let gate = Mutex::new(gate);
        let driver = BlockingActionDriver {
            apps_probe: Some(Box::new(move || {
                let _sent = entered.send(());
                if let Ok(gate) = gate.lock() {
                    let _released = gate.recv_timeout(Duration::from_secs(5));
                }
            })),
            ..BlockingActionDriver::new()
        };
        let engine = ComputerEngine::new(Arc::new(driver));
        assert_eq!(engine.active_lease_count(), 0);
        let (input, rx) = mpsc::channel();
        let (tx, output) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let handle = thread::spawn(move || {
            let res = NdjsonServer::new(engine).with_idle_exit_secs(1).run_interruptible(
                || ChannelBufReader::new(rx),
                ChannelLineWriter::new(tx),
                None,
            );
            drop(finished.send(res));
        });

        send_request(&input, "lease-free-job", "apps", Value::Null)?;
        blocked.recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?;
        assert_eq!(output.recv_timeout(Duration::from_millis(1300)), Err(mpsc::RecvTimeoutError::Timeout));
        unblock.send(()).map_err(|e| e.to_string())?;

        let first = receive_response(&output)?;
        let second = receive_response(&output)?;
        let (ack, reply) = if first["type"] == "event" { (first, second) } else { (second, first) };
        assert_eq!(ack["event"], "shutdown_ack");
        assert_eq!(reply["request_id"], "lease-free-job");
        assert_eq!(reply["ok"], true);
        result.recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
        handle.join().map_err(|_| "server panicked".to_string())?;
        drop(input);
        Ok(())
    }

    #[test]
    fn single_pass_serialization_matches_server_message_schema() -> Result<(), String> {
        let ok_bytes = encode_ok_line("req-1", &ShutdownResponse { ok: true, shutdown: true });
        let ok_direct: Value = serde_json::from_slice(&ok_bytes).map_err(|e| e.to_string())?;
        let ok_legacy =
            serde_json::to_value(ok_result("req-1".to_string(), ShutdownResponse { ok: true, shutdown: true }))
                .map_err(|e| e.to_string())?;
        assert_eq!(ok_direct, ok_legacy);

        let err_bytes = encode_err_line("req-2", DriverError::refused(RefusalCode::StaleElement, "gone"));
        let err_direct: Value = serde_json::from_slice(&err_bytes).map_err(|e| e.to_string())?;
        let err_legacy = serde_json::to_value(err_result(
            "req-2".to_string(),
            DriverError::refused(RefusalCode::StaleElement, "gone"),
        ))
        .map_err(|e| e.to_string())?;
        assert_eq!(err_direct, err_legacy);

        let proto_bytes = encode_protocol_error_line("bad frame");
        let proto_direct: Value = serde_json::from_slice(&proto_bytes).map_err(|e| e.to_string())?;
        let proto_legacy = serde_json::to_value(ServerMessage::ProtocolError { message: "bad frame".to_string() })
            .map_err(|e| e.to_string())?;
        assert_eq!(proto_direct, proto_legacy);

        for ev in [
            AsyncEvent::ShutdownAck,
            AsyncEvent::LeaseStopped { lease_id: "l-1".to_string(), reason: "stop".to_string() },
            AsyncEvent::ForegroundEnded {
                lease_id: "l-1".to_string(),
                foreground_id: "fg-1".to_string(),
                reason: "released".to_string(),
            },
        ] {
            let ev_bytes = encode_event_line(&ev);
            let ev_direct: Value = serde_json::from_slice(&ev_bytes).map_err(|e| e.to_string())?;
            let ev_legacy = serde_json::to_value(ServerMessage::Event(ev)).map_err(|e| e.to_string())?;
            assert_eq!(ev_direct, ev_legacy);
        }
        Ok(())
    }

    #[test]
    fn live_dispatch_panics_are_replies_and_both_lanes_stay_alive() -> Result<(), String> {
        let driver = Arc::new(BlockingActionDriver::new());
        driver.panic_in_apps.store(true, Ordering::Release);
        driver.panic_in_permissions.store(true, Ordering::Release);
        let server = NdjsonServer::new(ComputerEngine::new(driver)).with_idle_exit_secs(0);
        let (input, rx) = mpsc::channel();
        let (tx, output) = mpsc::channel();
        let server_thread =
            thread::spawn(move || server.run_stdio_live(ChannelBufReader::new(rx), ChannelLineWriter::new(tx)));
        for (id, method, panic) in [
            ("data-panic", "apps", Some("test driver panic")),
            ("control-panic", "health", Some("permission panic")),
            ("data-recovered", "apps", None),
            ("control-recovered", "health", None),
        ] {
            input
                .send(format!("{}\n", serde_json::json!({"request_id": id, "method": method})).into_bytes())
                .map_err(|e| e.to_string())?;
            let line = output.recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?;
            let response: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            assert_eq!(response["request_id"], id);
            assert_eq!(response["ok"], panic.is_none());
            if let Some(message) = panic {
                assert_eq!(response["error"]["message"], format!("internal panic in helper: {message}"));
            }
        }
        drop(input);
        server_thread.join().map_err(|_| "server panicked".to_string())?.map_err(|e| e.to_string())
    }

    #[test]
    fn repeated_query_projections_keep_full_window_refs() -> Result<(), String> {
        use crate::protocol::{ObserveRequest, TreeOutputMode};
        let server = NdjsonServer::new(ComputerEngine::new(Arc::new(BlockingActionDriver::new())));
        let lease = server
            .engine()
            .start(
                &parse_payload(serde_json::json!({
                    "app_id": "com.example.slow"
                }))
                .map_err(|e| e.message)?,
            )
            .map_err(|e| e.message)?;
        let mut req = ObserveRequest { lease_id: lease.lease_id, ..ObserveRequest::default() };
        let full = server.engine().observe(&req).map_err(|e| e.message)?;
        assert_eq!(full.output_mode, TreeOutputMode::Full);
        req.query = Some("Go".to_string());
        for _ in 0..crate::lease::MAX_RETAINED_SNAPSHOTS_PER_WINDOW + 2 {
            let projection = server.engine().observe(&req).map_err(|e| e.message)?;
            assert_eq!(projection.output_mode, TreeOutputMode::QueryProjection);
        }
        let receipt = server.engine().act(&serde_json::from_value(serde_json::json!({
            "lease_id": req.lease_id, "snapshot_id": full.snapshot_id,
            "kind": {"action": "click", "target": {"kind": "element", "element_id": 1, "element_token": "wrong-token"}}
        })).map_err(|e| e.to_string())?);
        assert_eq!(serde_json::to_value(receipt).map_err(|e| e.to_string())?["code"], "stale_element");
        Ok(())
    }

    #[test]
    fn control_plane_health_and_stop_respond_immediately_during_blocked_act() -> Result<(), String> {
        let driver = Arc::new(BlockingActionDriver::new());
        let entered = Arc::clone(&driver.entered);
        let unblocked_by_fence = Arc::clone(&driver.unblocked_by_fence);

        let engine = ComputerEngine::new(driver);
        let server = NdjsonServer::new(engine).with_idle_exit_secs(0);

        let (stdin_tx, stdin_rx) = mpsc::channel::<Vec<u8>>();
        let (stdout_tx, stdout_rx) = mpsc::channel::<String>();

        let server_thread = thread::spawn(move || {
            server.run_stdio_live(ChannelBufReader::new(stdin_rx), ChannelLineWriter::new(stdout_tx))
        });

        let send = |line: &str| -> Result<(), String> {
            stdin_tx.send(format!("{line}\n").into_bytes()).map_err(|e| e.to_string())
        };
        let recv = |timeout: Duration| -> Result<Value, String> {
            let raw = stdout_rx.recv_timeout(timeout).map_err(|e| format!("recv timeout: {e}"))?;
            serde_json::from_str(&raw).map_err(|e| e.to_string())
        };

        // 1. Start lease & observe on the FIFO data plane.
        send(r#"{"request_id":"req-start","method":"start","params":{"app_id":"com.example.slow"}}"#)?;
        let start_resp = recv(Duration::from_secs(2))?;
        assert_eq!(start_resp["request_id"], "req-start");
        assert_eq!(start_resp["ok"], true);
        let lease_id = start_resp["result"]["lease_id"].as_str().ok_or("missing lease_id")?.to_string();

        send(
            &serde_json::json!({
                "request_id": "req-obs",
                "method": "observe",
                "params": { "lease_id": lease_id }
            })
            .to_string(),
        )?;
        let obs_resp = recv(Duration::from_secs(2))?;
        assert_eq!(obs_resp["request_id"], "req-obs");
        assert_eq!(obs_resp["ok"], true);
        let snap_id = obs_resp["result"]["snapshot_id"].as_str().ok_or("missing snapshot_id")?.to_string();
        let token =
            obs_resp["result"]["elements"][0]["element_token"].as_str().ok_or("missing element_token")?.to_string();

        // 2. Dispatch a slow blocking `act` on the data plane and wait until it is actively in flight.
        send(
            &serde_json::json!({
                "request_id": "req-act",
                "method": "act",
                "params": {
                    "lease_id": lease_id,
                    "snapshot_id": snap_id,
                    "kind": {
                        "action": "click",
                        "target": { "kind": "element", "element_id": 1, "element_token": token }
                    }
                }
            })
            .to_string(),
        )?;
        {
            let guard = entered.0.lock().map_err(|_| "entered lock poisoned".to_string())?;
            let (flag, _) = entered
                .1
                .wait_timeout_while(guard, Duration::from_secs(2), |in_flight| !*in_flight)
                .map_err(|_| "entered wait failed".to_string())?;
            assert!(*flag, "blocking act did not enter driver::perform_action in time");
        }

        // 3. Control-plane `health` must respond immediately while `act` is still blocked in flight!
        let t_health = Instant::now();
        send(r#"{"request_id":"req-health","method":"health","params":{}}"#)?;
        let health_resp = recv(Duration::from_millis(500))?;
        assert_eq!(health_resp["request_id"], "req-health");
        assert_eq!(health_resp["ok"], true);
        assert!(t_health.elapsed() < Duration::from_millis(500));

        // 4. Control-plane `stop` must respond immediately AND trip `RevocationFence` mid-action!
        let t_stop = Instant::now();
        send(
            &serde_json::json!({
                "request_id": "req-stop",
                "method": "stop",
                "params": { "lease_id": lease_id, "reason": "user_abort", "user_initiated": true }
            })
            .to_string(),
        )?;
        let r1 = recv(Duration::from_millis(500))?;
        let r2 = recv(Duration::from_millis(500))?;
        assert!(t_stop.elapsed() < Duration::from_millis(500));

        let (stop_resp, act_resp) = if r1["request_id"] == "req-stop" { (r1, r2) } else { (r2, r1) };
        assert_eq!(stop_resp["request_id"], "req-stop");
        assert_eq!(stop_resp["ok"], true);
        assert_eq!(stop_resp["result"]["stopped"], true);

        assert_eq!(act_resp["request_id"], "req-act");
        assert_eq!(act_resp["ok"], true);
        assert_eq!(act_resp["result"]["effect"], "refused");
        assert_eq!(act_resp["result"]["code"], "lease_revoked");
        assert!(unblocked_by_fence.load(Ordering::Acquire), "act should have been unblocked by RevocationFence");

        // 5. Clean shutdown.
        send(r#"{"request_id":"req-shutdown","method":"shutdown","params":{}}"#)?;
        let shutdown_resp = recv(Duration::from_secs(1))?;
        assert_eq!(shutdown_resp["request_id"], "req-shutdown");
        assert_eq!(shutdown_resp["ok"], true);
        drop(stdin_tx);

        server_thread.join().map_err(|_| "server thread panicked".to_string())?.map_err(|e| e.to_string())?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_daemon_isolates_concurrent_clients_and_releases_on_disconnect() -> Result<(), String> {
        use std::os::unix::net::UnixStream;

        let driver = Arc::new(BlockingActionDriver::new());
        let engine = ComputerEngine::new(driver);
        let server = NdjsonServer::new(engine).with_idle_exit_secs(1);

        let sock_path = std::env::temp_dir().join(format!(
            "computah-test-sock-{}-{}.sock",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let daemon_sock = sock_path.clone();
        let daemon_thread = thread::spawn(move || server.run_unix_socket_daemon(&daemon_sock, None));

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut client_a = loop {
            match UnixStream::connect(&sock_path) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(15)),
                Err(err) => return Err(format!("failed to connect client A: {err}")),
            }
        };
        let mut client_b = UnixStream::connect(&sock_path).map_err(|e| e.to_string())?;
        let mut reader_a = BufReader::new(client_a.try_clone().map_err(|e| e.to_string())?);
        let mut reader_b = BufReader::new(client_b.try_clone().map_err(|e| e.to_string())?);

        let rpc = |w: &mut UnixStream, r: &mut BufReader<UnixStream>, req: &str| -> Result<Value, String> {
            writeln!(w, "{req}").map_err(|e| e.to_string())?;
            w.flush().map_err(|e| e.to_string())?;
            let mut line = String::new();
            r.read_line(&mut line).map_err(|e| e.to_string())?;
            serde_json::from_str(&line).map_err(|e| format!("bad json {line:?}: {e}"))
        };

        let start_a = rpc(
            &mut client_a,
            &mut reader_a,
            r#"{"request_id":"a1","method":"start","params":{"session_id":"sess-a","app_id":"com.example.slow"}}"#,
        )?;
        let start_b = rpc(
            &mut client_b,
            &mut reader_b,
            r#"{"request_id":"b1","method":"start","params":{"session_id":"sess-b","app_id":"com.example.slow"}}"#,
        )?;
        assert_eq!(start_a["ok"], true);
        assert_eq!(start_b["ok"], true);
        let lease_a = start_a["result"]["lease_id"].as_str().ok_or("missing lease_a")?.to_string();
        let lease_b = start_b["result"]["lease_id"].as_str().ok_or("missing lease_b")?.to_string();

        // Client B observes its own lease and acquires foreground so we can verify cross-client
        // isolation on `read_text` and both unscoped and targeted `end_foreground`.
        let obs_b_initial = rpc(
            &mut client_b,
            &mut reader_b,
            &serde_json::json!({
                "request_id": "b-obs-0",
                "method": "observe",
                "params": { "lease_id": lease_b, "include_screenshot": false }
            })
            .to_string(),
        )?;
        assert_eq!(obs_b_initial["ok"], true);
        let snap_b = obs_b_initial["result"]["snapshot_id"].as_str().ok_or("missing snap_b")?.to_string();
        let token_b = obs_b_initial["result"]["elements"][0]["element_token"]
            .as_str()
            .ok_or("missing token_b")?
            .to_string();

        let fg_b = rpc(
            &mut client_b,
            &mut reader_b,
            &serde_json::json!({
                "request_id": "b-fg",
                "method": "foreground",
                "params": { "lease_id": lease_b, "reason": "isolation_test" }
            })
            .to_string(),
        )?;
        assert_eq!(fg_b["ok"], true);
        assert_eq!(fg_b["result"]["active"], true);

        // Client A must NOT be allowed to read_text, observe, stop, or end_foreground on Client B's lease,
        // nor call unscoped `end_foreground({})` to release or leak Client B's foreground, nor remove an unowned display.
        let cross_read_text = rpc(
            &mut client_a,
            &mut reader_a,
            &serde_json::json!({
                "request_id": "a-hijack-read-text",
                "method": "read_text",
                "params": {
                    "lease_id": lease_b,
                    "snapshot_id": snap_b,
                    "target": { "element_id": 1, "element_token": token_b }
                }
            })
            .to_string(),
        )?;
        assert_eq!(cross_read_text["ok"], false);
        assert_eq!(cross_read_text["error"]["code"], "lease_not_owned");

        let cross_efg_empty_obj = rpc(
            &mut client_a,
            &mut reader_a,
            r#"{"request_id":"a-hijack-efg-empty","method":"end_foreground","params":{}}"#,
        )?;
        assert_eq!(cross_efg_empty_obj["ok"], false);
        assert_eq!(cross_efg_empty_obj["error"]["code"], "lease_not_owned");
        assert!(
            !cross_efg_empty_obj.to_string().contains(&lease_b),
            "unscoped end_foreground must not leak another client's lease_id: {cross_efg_empty_obj}"
        );

        let cross_efg_empty_str = rpc(
            &mut client_a,
            &mut reader_a,
            r#"{"request_id":"a-hijack-efg-blank","method":"end_foreground","params":{"lease_id":""}}"#,
        )?;
        assert_eq!(cross_efg_empty_str["ok"], false);
        assert_eq!(cross_efg_empty_str["error"]["code"], "lease_not_owned");

        let cross_efg_b = rpc(
            &mut client_a,
            &mut reader_a,
            &serde_json::json!({
                "request_id": "a-hijack-efg-b",
                "method": "end_foreground",
                "params": { "lease_id": lease_b }
            })
            .to_string(),
        )?;
        assert_eq!(cross_efg_b["ok"], false);
        assert_eq!(cross_efg_b["error"]["code"], "lease_not_owned");

        // Even with its own lease_id, Client A must not release or leak Client B's foreground.
        let cross_efg_a = rpc(
            &mut client_a,
            &mut reader_a,
            &serde_json::json!({
                "request_id": "a-own-efg",
                "method": "end_foreground",
                "params": { "lease_id": lease_a }
            })
            .to_string(),
        )?;
        assert_eq!(cross_efg_a["ok"], true);
        assert_eq!(cross_efg_a["result"]["ended"], false);
        assert_eq!(cross_efg_a["result"]["lease_id"], lease_a);

        // Client B's foreground must still be active and releasable only by Client B.
        let status_b = rpc(&mut client_b, &mut reader_b, r#"{"request_id":"b-status","method":"status","params":{}}"#)?;
        assert_eq!(status_b["ok"], true);
        assert_eq!(status_b["result"]["foreground_lease"], lease_b);

        let end_fg_b = rpc(
            &mut client_b,
            &mut reader_b,
            &serde_json::json!({
                "request_id": "b-end-fg",
                "method": "end_foreground",
                "params": { "lease_id": lease_b }
            })
            .to_string(),
        )?;
        // Client B may receive its own `foreground_ended` async event before or after the RPC reply.
        let end_fg_b = if end_fg_b["type"] == "event" {
            let mut line = String::new();
            reader_b.read_line(&mut line).map_err(|e| e.to_string())?;
            serde_json::from_str(&line).map_err(|e| format!("bad json {line:?}: {e}"))?
        } else {
            // Drain the accompanying `foreground_ended` async event so subsequent `rpc()` calls stay aligned.
            let mut line = String::new();
            reader_b.read_line(&mut line).map_err(|e| e.to_string())?;
            end_fg_b
        };
        assert_eq!(end_fg_b["ok"], true);
        assert_eq!(end_fg_b["result"]["ended"], true);
        assert_eq!(end_fg_b["result"]["lease_id"], lease_b);

        let cross_stop = rpc(
            &mut client_a,
            &mut reader_a,
            &serde_json::json!({
                "request_id": "a-hijack-stop",
                "method": "stop",
                "params": { "lease_id": lease_b }
            })
            .to_string(),
        )?;
        assert_eq!(cross_stop["ok"], false);
        assert_eq!(cross_stop["error"]["code"], "lease_not_owned");

        let cross_obs = rpc(
            &mut client_a,
            &mut reader_a,
            &serde_json::json!({
                "request_id": "a-hijack-obs",
                "method": "observe",
                "params": { "lease_id": lease_b, "include_screenshot": false }
            })
            .to_string(),
        )?;
        assert_eq!(cross_obs["ok"], false);
        assert_eq!(cross_obs["error"]["code"], "lease_not_owned");

        let cross_disp = rpc(
            &mut client_a,
            &mut reader_a,
            r#"{"request_id":"a-hijack-disp","method":"remove_display","params":{"display_id":999}}"#,
        )?;
        assert_eq!(cross_disp["ok"], false);
        assert_eq!(cross_disp["error"]["code"], "display_not_owned");

        // Client A shuts down -> daemon stays alive and Client B's lease stays active!
        let shut_a = rpc(&mut client_a, &mut reader_a, r#"{"request_id":"a2","method":"shutdown","params":{}}"#)?;
        assert_eq!(shut_a["ok"], true);
        drop(reader_a);
        drop(client_a);

        let health_b = rpc(&mut client_b, &mut reader_b, r#"{"request_id":"b2","method":"health","params":{}}"#)?;
        assert_eq!(health_b["ok"], true);
        assert_eq!(health_b["result"]["active_leases"], 1);

        let obs_b = rpc(
            &mut client_b,
            &mut reader_b,
            &serde_json::json!({
                "request_id": "b3",
                "method": "observe",
                "params": { "lease_id": lease_b, "include_screenshot": false }
            })
            .to_string(),
        )?;
        assert_eq!(obs_b["ok"], true);

        // Client B disconnects abruptly (EOF without shutdown) -> leases release -> idle exit cleans socket!
        drop(reader_b);
        drop(client_b);

        daemon_thread.join().map_err(|_| "daemon panicked".to_string())?.map_err(|e| e.to_string())?;
        assert!(!sock_path.exists(), "socket file should be removed on clean idle exit");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn proxy_exits_promptly_on_signal_with_stdin_open_and_preserves_sibling_client() -> Result<(), String> {
        use std::os::unix::net::UnixStream;
        use std::sync::mpsc;

        let driver = Arc::new(BlockingActionDriver::new());
        let engine = ComputerEngine::new(driver);
        let server = NdjsonServer::new(engine).with_idle_exit_secs(1);

        let sock_path = std::env::temp_dir().join(format!(
            "computah-proxy-sig-{}-{}.sock",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let daemon_sock = sock_path.clone();
        let daemon_thread = thread::spawn(move || server.run_unix_socket_daemon(&daemon_sock, None));

        let deadline = Instant::now() + Duration::from_secs(2);
        let proxy_stream = loop {
            match UnixStream::connect(&sock_path) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(15)),
                Err(err) => return Err(format!("failed to connect proxy stream: {err}")),
            }
        };
        let mut sibling = UnixStream::connect(&sock_path).map_err(|e| e.to_string())?;
        let mut sibling_reader = BufReader::new(sibling.try_clone().map_err(|e| e.to_string())?);

        let (mut stdin_writer, stdin_reader) = UnixStream::pair().map_err(|e| e.to_string())?;
        let (stdout_writer, stdout_reader) = UnixStream::pair().map_err(|e| e.to_string())?;
        let mut proxy_out = BufReader::new(stdout_reader);
        let (sig_tx, sig_rx) = mpsc::channel::<()>();

        let proxy_thread = thread::spawn(move || {
            proxy_stdio_to_unix_socket_with_io(
                proxy_stream,
                stdin_reader,
                stdout_writer,
                Some(Box::new(move || {
                    let _received = sig_rx.recv();
                })),
            )
        });

        // Start one lease through the proxy and one on the sibling client.
        writeln!(
            stdin_writer,
            r#"{{"request_id":"p1","method":"start","params":{{"session_id":"proxy-a","app_id":"com.example.slow"}}}}"#
        )
        .map_err(|e| e.to_string())?;
        stdin_writer.flush().map_err(|e| e.to_string())?;
        let mut proxy_line = String::new();
        proxy_out.read_line(&mut proxy_line).map_err(|e| e.to_string())?;
        let start_proxy: Value = serde_json::from_str(&proxy_line).map_err(|e| e.to_string())?;
        assert_eq!(start_proxy["ok"], true);

        writeln!(
            sibling,
            r#"{{"request_id":"s1","method":"start","params":{{"session_id":"sib-b","app_id":"com.example.slow"}}}}"#
        )
        .map_err(|e| e.to_string())?;
        sibling.flush().map_err(|e| e.to_string())?;
        let mut sib_line = String::new();
        sibling_reader.read_line(&mut sib_line).map_err(|e| e.to_string())?;
        let start_sib: Value = serde_json::from_str(&sib_line).map_err(|e| e.to_string())?;
        assert_eq!(start_sib["ok"], true);

        // Fire termination signal while proxy stdin remains open.
        let t0 = Instant::now();
        sig_tx.send(()).map_err(|e| e.to_string())?;
        proxy_thread.join().map_err(|_| "proxy thread panicked".to_string())?.map_err(|e| e.to_string())?;
        assert!(t0.elapsed() < Duration::from_secs(2), "proxy did not exit promptly on signal");
        drop(stdin_writer);

        // Wait briefly for the daemon to release the disconnected proxy's lease; sibling lease stays active.
        let lease_deadline = Instant::now() + Duration::from_secs(2);
        let active_leases = loop {
            writeln!(sibling, r#"{{"request_id":"s2","method":"health","params":{{}}}}"#).map_err(|e| e.to_string())?;
            sibling.flush().map_err(|e| e.to_string())?;
            sib_line.clear();
            sibling_reader.read_line(&mut sib_line).map_err(|e| e.to_string())?;
            let health: Value = serde_json::from_str(&sib_line).map_err(|e| e.to_string())?;
            assert_eq!(health["ok"], true);
            let count = health["result"]["active_leases"].as_u64();
            if count == Some(1) || Instant::now() >= lease_deadline {
                break count;
            }
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(active_leases, Some(1), "only proxy lease should be released while sibling lease stays active");

        drop(sibling_reader);
        drop(sibling);
        daemon_thread.join().map_err(|_| "daemon panicked".to_string())?.map_err(|e| e.to_string())?;
        assert!(!sock_path.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_daemon_refuses_to_remove_regular_file() -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!("computah-nonsock-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let regular_file = dir.join("precious.txt");
        std::fs::write(&regular_file, b"keep me").map_err(|e| e.to_string())?;

        let driver = Arc::new(BlockingActionDriver::new());
        let server = NdjsonServer::new(ComputerEngine::new(driver)).with_idle_exit_secs(1);
        let err = server.run_unix_socket_daemon(&regular_file, None).err().ok_or("expected AlreadyExists error")?;
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&regular_file).map_err(|e| e.to_string())?, "keep me");

        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn piped_stdin_eof_drains_queued_data_jobs_reliably() -> Result<(), String> {
        for _ in 0..20 {
            let driver = Arc::new(BlockingActionDriver::new());
            let (tx, output) = mpsc::channel();
            let input = br#"{"request_id":"a","method":"apps"}
{"request_id":"b","method":"apps"}
"#;
            NdjsonServer::new(ComputerEngine::new(driver))
                .with_idle_exit_secs(0)
                .run_stdio_live(&input[..], ChannelLineWriter::new(tx))
                .map_err(|e| e.to_string())?;
            let lines: Vec<Value> = output
                .try_iter()
                .map(|l| serde_json::from_str::<Value>(&l))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0]["request_id"], "a");
            assert_eq!(lines[0]["ok"], true);
            assert_eq!(lines[1]["request_id"], "b");
            assert_eq!(lines[1]["ok"], true);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_daemon_control_lane_runs_during_blocked_data_job() -> Result<(), String> {
        use std::os::unix::net::UnixStream;
        use std::sync::mpsc;

        let (entered, blocked) = mpsc::channel();
        let (unblock, gate) = mpsc::channel();
        let gate = Mutex::new(gate);
        let driver = BlockingActionDriver {
            apps_probe: Some(Box::new(move || {
                let _sent = entered.send(());
                if let Ok(g) = gate.lock() {
                    let _released = g.recv_timeout(Duration::from_secs(5));
                }
            })),
            ..BlockingActionDriver::new()
        };
        let sock_path = std::env::temp_dir().join(format!("computah-ctrl-lane-{}.sock", std::process::id()));
        drop(std::fs::remove_file(&sock_path));
        let daemon_sock = sock_path.clone();
        let daemon_thread = thread::spawn(move || {
            NdjsonServer::new(ComputerEngine::new(Arc::new(driver)))
                .with_idle_exit_secs(1)
                .run_unix_socket_daemon(&daemon_sock, None)
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut client = loop {
            if let Ok(s) = UnixStream::connect(&sock_path) {
                break s;
            }
            if Instant::now() >= deadline {
                return Err("socket daemon failed to bind".to_string());
            }
            thread::sleep(Duration::from_millis(10));
        };
        client.set_read_timeout(Some(Duration::from_secs(2))).map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(client.try_clone().map_err(|e| e.to_string())?);

        // Send blocking data-plane call (`apps`), wait until it enters the driver, then send `health`.
        writeln!(client, r#"{{"request_id":"slow-apps","method":"apps","params":{{}}}}"#).map_err(|e| e.to_string())?;
        client.flush().map_err(|e| e.to_string())?;
        blocked.recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?;

        writeln!(client, r#"{{"request_id":"fast-health","method":"health","params":{{}}}}"#).map_err(|e| e.to_string())?;
        client.flush().map_err(|e| e.to_string())?;

        // `health` must arrive BEFORE we unblock `apps`!
        let mut line = String::new();
        reader.read_line(&mut line).map_err(|e| e.to_string())?;
        let first: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        assert_eq!(first["request_id"], "fast-health");
        assert_eq!(first["ok"], true);

        unblock.send(()).map_err(|e| e.to_string())?;
        line.clear();
        reader.read_line(&mut line).map_err(|e| e.to_string())?;
        let second: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        assert_eq!(second["request_id"], "slow-apps");
        assert_eq!(second["ok"], true);

        drop(reader);
        drop(client);
        daemon_thread.join().map_err(|_| "daemon panicked".to_string())?.map_err(|e| e.to_string())?;
        Ok(())
    }

    #[test]
    fn read_text_preserves_newlines_pages_and_refuses_secure_or_stale_targets() -> Result<(), String> {
        let driver = Arc::new(BlockingActionDriver::new());
        let server = NdjsonServer::new(ComputerEngine::new(driver));
        let (start_msg, _) = server.dispatch_request(
            "s1".into(),
            "start",
            serde_json::json!({ "session_id": "test", "app_id": "com.example.slow" }),
        );
        let lease_id = match start_msg {
            ServerMessage::Result { ok: true, result: Some(v), .. } => {
                v["lease_id"].as_str().ok_or("missing lease_id")?.to_string()
            }
            other => return Err(format!("start failed: {other:?}")),
        };
        let (obs_msg, _) = server.dispatch_request(
            "o1".into(),
            "observe",
            serde_json::json!({ "lease_id": lease_id }),
        );
        let (snapshot_id, elem_id, elem_token) = match obs_msg {
            ServerMessage::Result { ok: true, result: Some(v), .. } => {
                let sid = v["snapshot_id"].as_str().ok_or("missing snapshot_id")?.to_string();
                let el = &v["elements"][0];
                (
                    sid,
                    el["element_id"].as_u64().ok_or("missing element_id")? as u32,
                    el["element_token"].as_str().ok_or("missing element_token")?.to_string(),
                )
            }
            other => return Err(format!("observe failed: {other:?}")),
        };

        // Valid read_text succeeds and returns paged text.
        let (rt_msg, _) = server.dispatch_request(
            "r1".into(),
            "read_text",
            serde_json::json!({
                "lease_id": lease_id,
                "snapshot_id": snapshot_id,
                "target": { "element_id": elem_id, "element_token": elem_token },
                "from": 0,
                "length": 100
            }),
        );
        match rt_msg {
            ServerMessage::Result { ok: true, result: Some(v), .. } => {
                assert_eq!(v["from"], 0);
                assert_eq!(v["truncated"], false);
            }
            other => return Err(format!("read_text failed: {other:?}")),
        }

        // Stale element token fails closed with stale_element.
        let (bad_msg, _) = server.dispatch_request(
            "r2".into(),
            "read_text",
            serde_json::json!({
                "lease_id": lease_id,
                "snapshot_id": snapshot_id,
                "target": { "element_id": elem_id, "element_token": "wrong-token" }
            }),
        );
        match bad_msg {
            ServerMessage::Result { ok: false, error: Some(err), .. } => {
                assert_eq!(err.refusal, Some(RefusalCode::StaleElement));
            }
            other => return Err(format!("expected StaleElement, got: {other:?}")),
        }

        // Helper slices newlines losslessly and normalizes CRLF -> LF.
        let (sliced, total, trunc) = crate::engine::slice_chars_window("line1\r\nline2\nline3", 6, 6);
        assert_eq!(sliced, "line2\n");
        assert_eq!(total, 17);
        assert!(trunc);
        Ok(())
    }
}
