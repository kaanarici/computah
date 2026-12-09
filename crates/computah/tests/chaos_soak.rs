//! Live wire reliability tests with injected driver faults and a separate native CLI smoke test.

use std::collections::HashSet;
use std::fmt::Debug;
use std::fs;
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use computah::diff::diff_trees;
use computah::driver::{ActionContext, DriverError};
use computah::lease::{AtomicFileJournal, MAX_RETAINED_SNAPSHOTS_PER_WINDOW};
use computah::protocol::{AsyncEvent, ProtocolError, SelfTestReport};
use computah::tree::{MAX_LABEL_CHARS, MAX_VALUE_CHARS, project_query, render_tree, summarize_elements};
use computah::{
    ActionEffect, AppInfo, AxFlags, AxNode, AxTree, CapturedImage, ComputerEngine, NdjsonServer, ObserveSurface,
    PermissionStatus, PlatformCapabilities, Rect, RefusalCode, RootKind, ServerMessage, SurfaceDriver, WindowInfo,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const DEADLINE: Duration = Duration::from_secs(2);
const PID: u32 = 5001;
const OTHER_PID: u32 = 5002;
const WINDOW: u64 = 42;
const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
const BOUNDS: Rect = Rect { x: 0.0, y: 0.0, width: 640.0, height: 480.0 };
static FD_TEST_LOCK: Mutex<()> = Mutex::new(());

#[track_caller]
fn check<T, E: Debug>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|err| panic!("{err:?}"))
}

fn node(id: u32, role: &str, label: &str) -> AxNode {
    AxNode {
        id,
        parent_id: None,
        depth: 0,
        role: role.into(),
        label: label.into(),
        value: None,
        value_total_chars: None,
        bounds: Some(BOUNDS),
        flags: AxFlags { enabled: true, ..AxFlags::default() },
        shortcut: None,
        secondary_actions: vec![],
        children: vec![],
    }
}

fn tree(nodes: Vec<AxNode>) -> AxTree {
    AxTree {
        root_kind: RootKind::Window,
        window_id: WINDOW,
        title: "Chaos fixture".into(),
        bounds: BOUNDS,
        nodes,
        focused_id: None,
        traversal_complete: true,
        incomplete_reason: None,
    }
}

struct Pause {
    entered: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

impl Pause {
    fn arm(slot: &Mutex<Option<Self>>) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, reached) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        assert!(check(slot.lock()).replace(Self { entered, resume: release }).is_none());
        (reached, resume)
    }

    fn at(slot: &Mutex<Option<Self>>) {
        let pause = check(slot.lock()).take();
        if let Some(pause) = pause
            && pause.entered.send(()).is_ok()
        {
            assert_ne!(pause.resume.recv_timeout(3 * DEADLINE), Err(mpsc::RecvTimeoutError::Timeout));
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug)]
enum Fault {
    Walk = 1,
    Act,
    Windows,
    Capture,
}

type EscapeHook = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Default)]
struct Driver {
    fault: AtomicU8,
    actions: AtomicUsize,
    retained: Mutex<HashSet<String>>,
    native_enabled: AtomicBool,
    unleased: AtomicUsize,
    escape: Mutex<Option<EscapeHook>>,
    walk_pause: Mutex<Option<Pause>>,
    act_pause: Mutex<Option<Pause>>,
    stopped_pause: Mutex<Option<Pause>>,
}

impl Driver {
    fn fail_if_armed(&self, fault: Fault) {
        assert!(self.fault.compare_exchange(fault as u8, 0, Relaxed, Relaxed).is_err(), "injected {fault:?} fault");
    }

    fn escape(&self, foreground_id: &Value) -> mpsc::Receiver<()> {
        let callback = check(self.escape.lock()).clone().unwrap_or_else(|| panic!("no Escape hook"));
        let id: String = decode(foreground_id.clone());
        let (done, completed) = mpsc::channel();
        thread::spawn(move || {
            callback(id);
            check(done.send(()));
        });
        completed
    }
}

impl SurfaceDriver for Driver {
    fn platform_name(&self) -> &'static str {
        "chaos"
    }
    fn minimum_os(&self) -> &'static str {
        "1"
    }
    fn supported_os(&self) -> bool {
        true
    }
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            platform: self.platform_name().into(),
            os_version: "1".into(),
            background_semantic_ax: true,
            background_input_routing: true,
            foreground_input_lock: true,
            occlusion_proof_capture: true,
            human_activity_yield: true,
            binary_signature_pinning: true,
            self_disclaim_available: false,
            optional_spi_focus_preserve: false,
            optional_spi_window_location: false,
        }
    }
    fn permissions(&self) -> PermissionStatus {
        PermissionStatus {
            accessibility_trusted: true,
            screen_recording_trusted: true,
            input_monitoring_trusted: true,
            ..PermissionStatus::default()
        }
    }
    fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError> {
        Ok([(PID, "com.example.chaos"), (OTHER_PID, "com.example.other")]
            .map(|(pid, name)| AppInfo {
                app_id: name.into(),
                name: name.into(),
                pid,
                bundle_path: None,
                code_identity: Some(format!("fake:{name}:fixture")),
                active: false,
                hidden: false,
            })
            .into())
    }
    fn list_windows(&self, pid: Option<u32>) -> Result<Vec<WindowInfo>, DriverError> {
        self.fail_if_armed(Fault::Windows);
        Ok(vec![WindowInfo {
            window_id: WINDOW,
            pid: pid.unwrap_or(PID),
            title: "Chaos fixture".into(),
            bounds: BOUNDS,
            focused: true,
            selectable: true,
            minimized: false,
            off_space: false,
            on_screen: true,
            layer: 0,
        }])
    }
    fn window_bounds(&self, _pid: u32, window_id: u64) -> Result<Option<Rect>, DriverError> {
        Ok((window_id == WINDOW).then_some(BOUNDS))
    }
    fn verify_app_identity(&self, _app: &AppInfo) -> Result<(), RefusalCode> {
        Ok(())
    }
    fn human_interacted_since(&self, _pid: u32, _window_id: u64, _since_epoch_ms: u64) -> bool {
        false
    }
    fn observe_tree(&self, _: u32, _: Option<u64>, _: bool, _: usize, slot: &str) -> Result<AxTree, DriverError> {
        assert!(check(self.retained.lock()).insert(slot.into()), "duplicate native slot {slot}");
        let mut editor = node(1, "AXTextField", "Editor");
        editor.flags.settable = true;
        editor.value = Some(format!("edit {}", self.actions.load(Relaxed)));
        let mut nodes = vec![editor];
        nodes.extend((2..=12).map(|id| node(id, "AXStaticText", "Stable accessibility context")));
        Ok(tree(nodes))
    }
    fn observe_surface_tree(
        &self,
        pid: u32,
        window_id: Option<u64>,
        _: bool,
        _: ObserveSurface,
        whole: bool,
        max_chars: usize,
        slot: &str,
    ) -> Result<AxTree, DriverError> {
        self.fail_if_armed(Fault::Walk);
        Pause::at(&self.walk_pause);
        self.observe_tree(pid, window_id, whole, max_chars, slot)
    }
    fn capture_window(&self, _: u32, window_id: u64, _: u32) -> Result<CapturedImage, DriverError> {
        self.fail_if_armed(Fault::Capture);
        Ok(CapturedImage {
            data_url: PNG.into(),
            width: 1,
            height: 1,
            scale_x: BOUNDS.width,
            scale_y: BOUNDS.height,
            window_id,
            captured_bounds: BOUNDS,
            capture_backend: Some("fixture".into()),
            frame_hash: None,
            unchanged: false,
        })
    }
    fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect {
        self.fail_if_armed(Fault::Act);
        Pause::at(&self.act_pause);
        if let Err(refused) = ctx.fence.check() {
            return refused;
        }
        self.actions.fetch_add(1, Relaxed);
        ActionEffect::unverifiable("fixture dispatch")
    }
    fn enter_foreground(&self, _: &str, _: &str) -> Result<(), DriverError> {
        Ok(())
    }
    fn leave_foreground(&self, _: &str) {}
    fn set_escape_callback(&self, callback: EscapeHook) {
        *check(self.escape.lock()) = Some(callback);
    }
    fn on_lease_started(&self, _: &str, _: u64, pid: u32, _: Option<u64>) {
        if pid == PID {
            self.native_enabled.store(true, Relaxed);
        }
    }
    fn on_lease_stopped(&self, _: &str) {
        Pause::at(&self.stopped_pause);
    }
    fn on_app_unleased(&self, pid: u32) {
        if pid == PID {
            self.unleased.fetch_add(1, Relaxed);
            self.native_enabled.store(false, Relaxed);
        }
    }
    fn release_snapshot(&self, slot: &str) {
        check(self.retained.lock()).remove(slot);
    }
}

enum Input {
    Bytes(Vec<u8>),
    Drained(mpsc::Sender<()>),
}

struct Stdin {
    chunks: mpsc::Receiver<Input>,
    cursor: Cursor<Vec<u8>>,
}

impl Read for Stdin {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let len = self.cursor.read(buf)?;
            if len != 0 || buf.is_empty() {
                return Ok(len);
            }
            match self.chunks.recv() {
                Ok(Input::Bytes(bytes)) => self.cursor = Cursor::new(bytes),
                Ok(Input::Drained(ack)) => drop(ack.send(())),
                Err(_) => return Ok(0),
            }
        }
    }
}

struct Stdout {
    frames: mpsc::Sender<Vec<u8>>,
    pause: Arc<Mutex<Option<Pause>>>,
    pending: Vec<u8>,
}

impl Write for Stdout {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Pause::at(&self.pause);
        self.pending.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.frames.send(std::mem::take(&mut self.pending)).map_err(io::Error::other)
    }
}

struct Live {
    input: mpsc::Sender<Input>,
    output: mpsc::Receiver<Vec<u8>>,
    done: mpsc::Receiver<io::Result<()>>,
    thread: thread::JoinHandle<()>,
    writer_pause: Arc<Mutex<Option<Pause>>>,
    events: Vec<AsyncEvent>,
    sequence: usize,
}

impl Live {
    fn new(engine: ComputerEngine) -> Self {
        let (input, chunks) = mpsc::channel();
        let (frames, output) = mpsc::channel();
        let (exit, done) = mpsc::channel();
        let writer_pause = Arc::new(Mutex::new(None));
        let stdout = Stdout { frames, pause: Arc::clone(&writer_pause), pending: Vec::new() };
        let thread = thread::spawn(move || {
            let reader = BufReader::new(Stdin { chunks, cursor: Cursor::default() });
            drop(exit.send(NdjsonServer::new(engine).run_stdio_live(reader, stdout)));
        });
        Self { input, output, done, thread, writer_pause, events: vec![], sequence: 0 }
    }

    fn raw(&self, bytes: Vec<u8>) {
        assert!(self.input.send(Input::Bytes(bytes)).is_ok(), "live input closed");
    }

    fn send(&mut self, method: &str, params: Value) -> String {
        self.sequence += 1;
        let id = format!("rpc-{}", self.sequence);
        self.raw(request(&id, method, params));
        id
    }

    #[track_caller]
    fn next(&self) -> ServerMessage {
        parse_line(&check(self.output.recv_timeout(DEADLINE)))
    }

    #[track_caller]
    fn reply(&mut self, id: &str) -> Result<Value, ProtocolError> {
        let until = Instant::now() + DEADLINE;
        loop {
            let bytes = check(self.output.recv_timeout(until.saturating_duration_since(Instant::now())));
            match parse_line(&bytes) {
                ServerMessage::Event(event) => self.events.push(event),
                message => return response(message, id),
            }
        }
    }

    #[track_caller]
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        check(self.reply(&id))
    }

    fn input_drained(&self) {
        let (done, drained) = mpsc::channel();
        check(self.input.send(Input::Drained(done)));
        check(drained.recv_timeout(DEADLINE));
    }

    fn finish(self) {
        check(check(self.done.recv_timeout(DEADLINE)));
        check(self.thread.join());
        assert_eq!(self.output.try_recv(), Err(mpsc::TryRecvError::Disconnected), "extra output after shutdown");
    }
}

fn request(id: &str, method: &str, params: Value) -> Vec<u8> {
    let mut bytes = check(serde_json::to_vec(&json!({"request_id": id, "method": method, "params": params})));
    bytes.push(b'\n');
    bytes
}

#[track_caller]
fn parse_line(line: &[u8]) -> ServerMessage {
    assert_eq!(line.last(), Some(&b'\n'), "unterminated NDJSON output");
    check(serde_json::from_slice(line))
}

#[track_caller]
fn response(message: ServerMessage, id: &str) -> Result<Value, ProtocolError> {
    match message {
        ServerMessage::Result { request_id, ok, result, error } => {
            assert_eq!(request_id, id);
            match (ok, result, error) {
                (true, Some(result), None) => Ok(result),
                (false, None, Some(error)) => Err(error),
                _ => panic!("invalid result/error shape for {id}"),
            }
        }
        other => panic!("expected response for {id}, got {other:?}"),
    }
}

#[track_caller]
fn decode<T: DeserializeOwned>(value: Value) -> T {
    check(serde_json::from_value(value))
}

fn start(live: &mut Live, pid: u32) -> Value {
    let lease = live.call("start", json!({"pid": pid, "window_id": WINDOW, "reset_user_stop": true}));
    assert_eq!(lease["app"]["pid"], pid);
    assert!(lease["lease_id"].is_string() && lease["generation"].is_u64());
    lease
}

fn observe(lease: &Value, options: Value) -> Value {
    let mut params = json!({"lease_id": lease["lease_id"], "generation": lease["generation"]});
    if let (Some(params), Value::Object(options)) = (params.as_object_mut(), options) {
        params.extend(options);
    }
    params
}

fn act(lease: &Value, snap: &Value, tool_call_id: &str, mode: &str) -> Value {
    let element = &snap["elements"][0];
    json!({
        "lease_id": lease["lease_id"], "generation": lease["generation"], "snapshot_id": snap["snapshot_id"],
        "delivery_mode": mode, "tool_call_id": tool_call_id,
        "kind": {"action": "set_value", "target": {
            "element_id": element["element_id"], "element_token": element["element_token"]
        }, "value": "edited"}
    })
}

fn foreground(live: &mut Live, lease: &Value) -> Value {
    let reply = live.call("foreground", json!({"lease_id": lease["lease_id"], "reason": "chaos fixture"}));
    assert_eq!(reply["active"], true);
    reply["foreground_id"].clone()
}

fn shutdown(live: &mut Live) {
    assert_eq!(live.call("shutdown", Value::Null), json!({"ok": true, "shutdown": true}));
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let nonce = check(SystemTime::now().duration_since(UNIX_EPOCH)).as_nanos();
        let path = std::env::temp_dir().join(format!(
            "computah-chaos-{}-{nonce}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Relaxed)
        ));
        check(fs::create_dir(&path));
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

#[cfg(unix)]
fn fd_count() -> isize {
    #[cfg(target_os = "macos")]
    let path = "/dev/fd";
    #[cfg(target_os = "linux")]
    let path = "/proc/self/fd";
    check(isize::try_from(check(fs::read_dir(path)).map(check).count()))
}

fn journal_usage(dir: &Path) -> (usize, u64, u64) {
    let mut count = 0;
    let mut bytes = 0;
    let mut oldest = u64::MAX;
    for entry in check(fs::read_dir(dir)).map(check) {
        let name = entry.file_name();
        if name == "journal.lock" {
            assert_eq!(check(entry.metadata()).len(), 0);
            continue;
        }
        let segment = name
            .to_str()
            .and_then(|s| s.strip_prefix("journal-"))
            .and_then(|s| s.strip_suffix(".jsonl"))
            .unwrap_or_else(|| panic!("unexpected journal file {name:?}"));
        oldest = oldest.min(check(segment.parse()));
        let len = check(entry.metadata()).len();
        assert!((1..=512 * 1024).contains(&len), "invalid journal segment size {len}");
        count += 1;
        bytes += len;
    }
    assert!((1..=4).contains(&count), "journal holds {count} segments");
    assert!(bytes <= 4 * 512 * 1024, "journal holds {bytes} bytes");
    (count, bytes, oldest)
}

#[test]
fn live_mixed_rpc_soak_bounds_snapshots_fds_and_journal() {
    let _exclusive_fds = FD_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let scratch = Scratch::new();
    let dir = scratch.0.join("journal");
    let driver = Arc::new(Driver::default());
    let engine = ComputerEngine::new(driver.clone(), Arc::new(AtomicFileJournal::new(dir.clone())));
    let padding = "x".repeat(4096);
    #[cfg(unix)]
    let before = fd_count();
    let mut live = Live::new(engine);
    let begun = Instant::now();
    let (mut peak_slots, mut peak_segments, mut peak_bytes) = (0, 0, 0);
    let mut initial_segment = None;
    for cycle in 0..100 {
        let lease = start(&mut live, PID);
        let fg = foreground(&mut live, &lease);
        assert_eq!(
            live.call(
                "end_foreground",
                json!({
                    "lease_id": lease["lease_id"], "foreground_id": fg
                })
            )["ended"],
            true
        );
        assert_eq!(
            live.call("update_permissions", json!({"permission_fingerprint": "default"}))["revoked_leases"],
            json!([])
        );
        assert_eq!(live.call("keepalive", json!({"lease_id": lease["lease_id"]}))["generation"], lease["generation"]);
        assert_eq!(live.call("status", Value::Null)["active_leases"], 1);
        assert_eq!(live.call("health", Value::Null)["protocol_version"], 1);

        let steps_per_cycle = MAX_RETAINED_SNAPSHOTS_PER_WINDOW + 2;
        for step in 0..steps_per_cycle {
            let (options, mode) = match step {
                0 => (json!({"disable_diffing": true}), "full"),
                1..=6 => (json!({}), "diff"),
                7 => (json!({"query": "Editor"}), "query_projection"),
                8 => (json!({"include_screenshot": true, "disable_diffing": true}), "full"),
                _ => (json!({}), "unchanged"),
            };
            let snap = live.call("observe", observe(&lease, options));
            assert_eq!(snap["lease_id"], lease["lease_id"]);
            assert_eq!(snap["output_mode"], mode, "cycle {cycle}, observe {step}");
            if step == 8 {
                assert_eq!(snap["screenshot"]["data_url"], PNG);
            }
            let slots = check(driver.retained.lock()).len();
            assert!((1..=MAX_RETAINED_SNAPSHOTS_PER_WINDOW).contains(&slots));
            peak_slots = peak_slots.max(slots);
            if step < 6 {
                let receipt = live.call("act", act(&lease, &snap, &format!("{cycle}-{step}-{padding}"), "background"));
                assert_eq!(receipt["effect"], "unverifiable");
                assert_eq!(receipt["snapshot_id"], snap["snapshot_id"]);
                assert!(receipt["non_replayable_id"].is_string());
            }
        }

        assert_eq!(live.call("stop", json!({"lease_id": lease["lease_id"]}))["stopped"], true);
        assert!(check(driver.retained.lock()).is_empty(), "cycle {cycle} retained native snapshots after stop");
        assert!(
            matches!(live.events.as_slice(), [AsyncEvent::ForegroundEnded { foreground_id, .. }] if *foreground_id == fg)
        );
        live.events.clear();
        let (count, bytes, oldest) = journal_usage(&dir);
        initial_segment.get_or_insert(oldest);
        peak_segments = peak_segments.max(count);
        peak_bytes = peak_bytes.max(bytes);
    }
    let elapsed = begun.elapsed();
    let rpc_count = live.sequence;
    let expected_rpcs = 100 * (8 + (MAX_RETAINED_SNAPSHOTS_PER_WINDOW + 2) + 6);
    assert_eq!(rpc_count, expected_rpcs);
    assert_eq!(driver.actions.load(Relaxed), 600);
    assert_eq!(peak_slots, MAX_RETAINED_SNAPSHOTS_PER_WINDOW);
    assert!(journal_usage(&dir).2 > initial_segment.unwrap_or(u64::MAX), "never exercised segment eviction");
    #[cfg(unix)]
    let after = fd_count();
    #[cfg(unix)]
    assert!(after - before <= 4, "open FD count grew from {before} to {after}");

    shutdown(&mut live);
    live.finish();
    #[cfg(unix)]
    let closed = fd_count();
    #[cfg(unix)]
    assert!(closed - before <= 4, "open FD count after shutdown grew from {before} to {closed}");
    eprintln!(
        "soak: {rpc_count} RPCs in {:.3}s ({:.0} RPC/s), peak {peak_slots} slots, {peak_segments} segments, {peak_bytes} journal bytes",
        elapsed.as_secs_f64(),
        rpc_count as f64 / elapsed.as_secs_f64()
    );
    #[cfg(unix)]
    eprintln!("soak: open FDs {before} -> {after} -> {closed} (post-soak delta {:+})", after - before);
}

#[test]
fn driver_panics_are_structured_and_do_not_zombify_live_server() {
    let driver = Arc::new(Driver::default());
    let engine = ComputerEngine::with_memory_journal(driver.clone());
    let mut live = Live::new(engine);
    let lease = start(&mut live, PID);
    let mut snap = live.call("observe", observe(&lease, json!({})));
    let faults = [Fault::Walk, Fault::Act, Fault::Windows, Fault::Capture];
    for round in 0..12 {
        for offset in 0..faults.len() {
            let fault = faults[(round + offset) % faults.len()];
            let (method, params) = match fault {
                Fault::Walk => ("observe", observe(&lease, json!({}))),
                Fault::Act => ("act", act(&lease, &snap, "fault", "background")),
                Fault::Windows => ("windows", json!({"lease_id": lease["lease_id"]})),
                Fault::Capture => ("observe", observe(&lease, json!({"include_screenshot": true}))),
            };
            driver.fault.store(fault as u8, Relaxed);
            let id = live.send(method, params.clone());
            let Err(error) = live.reply(&id) else { panic!("{fault:?} panic returned success") };
            assert_eq!(error.code, "driver_error");
            assert!(error.message.contains(&format!("injected {fault:?} fault")));
            assert_eq!(error.message.contains("delivery uncertain"), matches!(fault, Fault::Act));
            assert_eq!(driver.fault.load(Relaxed), 0);
            assert_eq!(live.call("health", Value::Null)["active_leases"], 1);
            assert_eq!(live.call("keepalive", json!({"lease_id": lease["lease_id"]}))["alive"], true);

            let recovered = live.call(method, params);
            match fault {
                Fault::Walk | Fault::Capture => {
                    assert_ne!(recovered["snapshot_id"], snap["snapshot_id"]);
                    if matches!(fault, Fault::Capture) {
                        assert_eq!(recovered["screenshot"]["data_url"], PNG);
                    }
                    snap = recovered;
                }
                Fault::Windows => assert_eq!(recovered[0]["pid"], PID),
                Fault::Act => assert_eq!(recovered["effect"], "unverifiable"),
            }
        }
    }
    assert_eq!(driver.actions.load(Relaxed), 12);
    assert_eq!(live.call("stop", json!({"lease_id": lease["lease_id"]}))["stopped"], true);
    shutdown(&mut live);
    live.finish();
}

#[test]
fn capture_panic_does_not_leak_previously_walked_snapshot_handles() {
    let driver = Arc::new(Driver::default());
    let mut live = Live::new(ComputerEngine::with_memory_journal(driver.clone()));
    let lease = start(&mut live, PID);
    driver.fault.store(Fault::Capture as u8, Relaxed);
    let id = live.send("observe", observe(&lease, json!({"include_screenshot": true})));
    let Err(error) = live.reply(&id) else { panic!("capture panic returned success") };
    assert!(error.message.contains("injected Capture fault"));
    assert_eq!(live.call("stop", json!({"lease_id": lease["lease_id"]}))["stopped"], true);
    shutdown(&mut live);
    live.finish();
    let leaked = check(driver.retained.lock()).len();
    assert_eq!(leaked, 0, "native handles from panicking observe/capture survived stop and shutdown");
}

#[test]
fn control_storm_stays_live_with_blocked_driver_and_stdout() {
    let driver = Arc::new(Driver::default());
    let engine = ComputerEngine::with_memory_journal(driver.clone());
    let mut live = Live::new(engine);
    for blocked in [Fault::Act, Fault::Walk] {
        let primary = start(&mut live, PID);
        let secondary = start(&mut live, OTHER_PID);
        let fg = foreground(&mut live, &primary);
        let snap = live.call("observe", observe(&primary, json!({})));

        let (driver_entered, resume_driver) = match blocked {
            Fault::Act => Pause::arm(&driver.act_pause),
            _ => Pause::arm(&driver.walk_pause),
        };
        let data = match blocked {
            Fault::Act => live.send("act", act(&primary, &snap, "blocked", "foreground")),
            _ => live.send("observe", observe(&primary, json!({}))),
        };
        check(driver_entered.recv_timeout(DEADLINE));

        let (writer_entered, resume_writer) = Pause::arm(&live.writer_pause);
        let parked = live.send("health", Value::Null);
        check(writer_entered.recv_timeout(DEADLINE));
        assert_eq!(live.output.try_recv(), Err(mpsc::TryRecvError::Empty));

        let begun = Instant::now();
        let pressed = driver.escape(&fg);
        let stop = live.send("stop", json!({"lease_id": secondary["lease_id"]}));
        let end = live.send("end_foreground", json!({"lease_id": primary["lease_id"], "foreground_id": fg}));
        let health: Vec<_> = (0..32).map(|_| live.send("health", Value::Null)).collect();
        live.input_drained();
        check(pressed.recv_timeout(DEADLINE));
        assert_eq!(live.output.try_recv(), Err(mpsc::TryRecvError::Empty));

        check(resume_writer.send(()));
        assert_eq!(check(live.reply(&parked))["active_leases"], 2);
        assert_eq!(check(live.reply(&stop))["stopped"], true);
        assert!(check(live.reply(&end))["ended"].is_boolean());
        for id in health {
            assert_eq!(check(live.reply(&id))["protocol_version"], 1);
        }
        let drained = live.call("status", Value::Null);
        assert_eq!(drained["active_leases"], 0);
        assert_eq!(drained["foreground_lease"], Value::Null);
        assert_eq!(live.events.len(), 2, "unexpected control events {:?}", live.events);
        assert!(live.events.iter().any(|event| matches!(
            event, AsyncEvent::ForegroundEnded { lease_id, foreground_id, .. }
                if *lease_id == primary["lease_id"] && *foreground_id == fg
        )));
        assert!(live.events.iter().any(|event| matches!(
            event, AsyncEvent::LeaseStopped { lease_id, reason }
                if *lease_id == primary["lease_id"] && reason == "escape_pressed"
        )));
        assert!(begun.elapsed() < DEADLINE, "slow control replies/events under backpressure");
        live.events.clear();

        check(resume_driver.send(()));
        match blocked {
            Fault::Act => {
                let receipt = check(live.reply(&data));
                assert_eq!(receipt["effect"], "refused");
                assert_eq!(receipt["code"], "lease_revoked");
                assert!(receipt["non_replayable_id"].is_string());
            }
            _ => {
                let Err(error) = live.reply(&data) else { panic!("revoked observe returned a snapshot") };
                assert_eq!(error.refusal, Some(RefusalCode::LeaseRevoked));
            }
        }
        assert_eq!(driver.actions.load(Relaxed), 0, "revoked action posted input");
        assert!(check(driver.retained.lock()).is_empty());
    }
    shutdown(&mut live);
    live.finish();
}

#[test]
fn fifty_releases_cannot_disable_a_released_and_reacquired_pid() {
    let driver = Arc::new(Driver::default());
    let engine = ComputerEngine::with_memory_journal(driver.clone());
    let mut live = Live::new(engine);
    let mut lease = start(&mut live, PID);
    for cycle in 0..50 {
        let fg = foreground(&mut live, &lease);
        let (stopped, resume) = Pause::arm(&driver.stopped_pause);
        let pressed = driver.escape(&fg);
        // Escape removed the old lease but has not reached the native PID cleanup yet.
        check(stopped.recv_timeout(DEADLINE));
        let replacement = start(&mut live, PID);
        assert_ne!(replacement["lease_id"], lease["lease_id"]);
        assert!(replacement["generation"].as_u64() > lease["generation"].as_u64());
        assert_eq!(live.call("stop", json!({"lease_id": lease["lease_id"]}))["stopped"], false);
        check(resume.send(()));
        check(pressed.recv_timeout(DEADLINE));
        assert!(driver.native_enabled.load(Relaxed), "stale unlease disabled PID on cycle {cycle}");
        assert_eq!(driver.unleased.load(Relaxed), 0, "stale on_app_unleased on cycle {cycle}");
        let keepalive = live.call("keepalive", json!({"lease_id": replacement["lease_id"]}));
        assert_eq!(keepalive["generation"], replacement["generation"]);
        assert!(matches!(
            live.events.as_slice(),
            [AsyncEvent::ForegroundEnded { foreground_id, .. }, AsyncEvent::LeaseStopped { lease_id, reason }]
                if *foreground_id == fg && *lease_id == lease["lease_id"] && reason == "escape_pressed"
        ));
        live.events.clear();
        lease = replacement;
    }
    assert_eq!(live.call("stop", json!({"lease_id": lease["lease_id"]}))["stopped"], true);
    assert!(!driver.native_enabled.load(Relaxed));
    assert_eq!(driver.unleased.load(Relaxed), 1, "the final unlease must actually run");
    shutdown(&mut live);
    live.finish();
}

#[test]
fn shutdown_follows_completed_data_receipts_and_waits_for_in_flight_work() {
    let driver = Arc::new(Driver::default());
    let engine = ComputerEngine::with_memory_journal(driver.clone());
    let mut live = Live::new(engine);
    let lease = start(&mut live, PID);
    let snap = live.call("observe", observe(&lease, json!({})));
    let (writer_entered, resume_writer) = Pause::arm(&live.writer_pause);
    let parked = live.send("health", Value::Null);
    check(writer_entered.recv_timeout(DEADLINE));

    let completed: Vec<_> =
        (0..3).map(|n| live.send("act", act(&lease, &snap, &n.to_string(), "background"))).collect();
    // A FIFO data-plane marker proves every action returned and its receipt is in the blocked writer queue.
    let (worker_entered, resume_worker) = Pause::arm(&driver.walk_pause);
    let pending = live.send("observe", observe(&lease, json!({})));
    check(worker_entered.recv_timeout(DEADLINE));
    assert_eq!(driver.actions.load(Relaxed), 3);

    let (cleanup_entered, resume_cleanup) = Pause::arm(&driver.stopped_pause);
    let shutdown = live.send("shutdown", Value::Null);
    check(cleanup_entered.recv_timeout(DEADLINE));
    check(resume_cleanup.send(()));
    check(resume_writer.send(()));
    assert_eq!(check(live.reply(&parked))["protocol_version"], 1);
    for id in completed {
        let receipt = check(live.reply(&id));
        assert_eq!(receipt["effect"], "unverifiable");
        assert_eq!(receipt["snapshot_id"], snap["snapshot_id"]);
        assert!(receipt["non_replayable_id"].is_string());
    }
    assert_eq!(live.output.recv_timeout(Duration::from_millis(50)), Err(mpsc::RecvTimeoutError::Timeout));
    check(resume_worker.send(()));
    let Err(error) = live.reply(&pending) else { panic!("shutdown allowed the pending observe to publish") };
    assert_eq!(error.refusal, Some(RefusalCode::LeaseRevoked));
    assert_eq!(check(live.reply(&shutdown)), json!({"ok": true, "shutdown": true}));
    assert!(check(driver.retained.lock()).is_empty());
    live.finish();
}

#[test]
fn deep_cyclic_trees_render_diff_project_and_summarize_within_limits() {
    let mut graph = tree(
        (1..=10_000)
            .map(|id| {
                let label = if id == 10_000 || id == 1 { "Needle" } else { "Context" };
                let mut entry = node(id, "AXGroup", label);
                entry.parent_id = Some(if id == 1 { 10_000 } else { id - 1 });
                entry.children = vec![if id == 10_000 { 1 } else { id + 1 }];
                entry.depth = id as usize - 1;
                entry
            })
            .collect(),
    );
    const BUDGET: usize = 4096;
    let before = render_tree(&graph, BUDGET);
    assert!(before.truncated);
    assert_eq!(before.total_nodes, 10_000);
    assert!((1..10_000).contains(&before.shown_nodes));
    assert!(before.markdown.len() <= BUDGET && before.markdown.chars().count() <= BUDGET);
    let query = project_query(&graph, "needle", BUDGET);
    assert_eq!(query.matched_nodes, 2);
    assert!((2..=2 + 2 * (128 + 8)).contains(&query.shown_nodes));
    assert!(query.markdown.len() <= BUDGET && query.markdown.chars().count() <= BUDGET);
    let elements = summarize_elements(&graph);
    assert_eq!(elements.len(), 10_000);
    assert_eq!(elements.last().map(|el| el.depth), Some(9_999));

    graph.nodes[0].label.push_str(" changed");
    let after = render_tree(&graph, BUDGET);
    let diff = diff_trees(&before, &after);
    assert_eq!(diff.stats.changed_lines, 1);
    assert!(diff.text.contains("Needle changed"));
    assert!(diff.text.len() <= BUDGET && diff.text.chars().count() <= BUDGET);
}

#[test]
fn hostile_labels_values_and_credential_fields_are_sanitized_and_redacted() {
    let spoofs = ['\0', '\u{202e}', '\u{2067}'];
    let mut huge = node(1, "AXTextField", "Marker\0\u{202e}\u{2067}");
    huge.label.push_str(&"🦀".repeat(256 * 1024));
    huge.value = Some(format!("visible\0\u{202e}\u{2067}{}", "🧪".repeat(256 * 1024)));
    let mut nodes = vec![huge];
    for (offset, (role, label)) in [
        ("  pAsSwOrD TeXt  ", "Credential A"),
        ("  aXtExTfIeLd  ", "  CrEdIt \t CaRd NuMbEr  "),
        ("AXTextField", " \t cVv \n"),
        ("AXEdit", "  SeCuRiTy \t CoDe  "),
        ("AXEdit", "Credential E"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut field = node(offset as u32 + 2, role, label);
        field.value = Some(format!("secret-value-{offset}-must-never-appear"));
        field.flags.sensitive = offset == 4;
        field.flags.settable = true;
        nodes.push(field);
    }
    let mut input = tree(nodes);
    let elements = summarize_elements(&input);
    assert_eq!(elements.len(), 6);
    assert!(elements[0].label.starts_with("Marker"));
    assert_eq!(elements[0].label.chars().count(), MAX_LABEL_CHARS);
    let public_value = elements[0].value.as_deref().unwrap_or_default();
    assert!(public_value.starts_with("visible"));
    assert_eq!(public_value.chars().count(), MAX_VALUE_CHARS);
    assert!(!elements[0].label.contains(spoofs) && !public_value.contains(spoofs));
    for el in &elements[1..] {
        assert_eq!(el.value.as_deref(), Some("[redacted]"), "unredacted field id {}", el.element_id);
        assert!(el.verbs.is_empty(), "credential field {} advertises an action", el.element_id);
    }
    let full = render_tree(&input, 4096);
    let projected = project_query(&input, "[redacted]", 4096);
    input.nodes[0].label.insert_str(0, "updated ");
    let diff = diff_trees(&full, &render_tree(&input, 4096));
    for text in [&full.markdown, &projected.markdown, &diff.text] {
        assert!(!text.contains("secret-value-"));
        assert!(!text.contains(spoofs));
        assert!(text.len() <= 4096 && text.chars().count() <= 4096);
    }
    assert_eq!(full.markdown.matches("[redacted]").count(), 5);
    assert_eq!(projected.matched_nodes, 5);
    assert_eq!(projected.markdown.matches("[redacted]").count(), 6, "one header and five redacted values");
}

#[test]
fn oversized_multibyte_fields_do_not_overrun_minimum_byte_budget() {
    let mut huge = node(1, "AXTextField", &"🦀".repeat(256 * 1024));
    huge.value = Some("🧪".repeat(256 * 1024));
    let input = tree(vec![huge]);
    let budget = computah::tree::resolve_char_budget(false, Some(1));
    let full = render_tree(&input, budget);
    let projected = project_query(&input, "textfield", budget);
    let diff = diff_trees(&render_tree(&tree(vec![]), budget), &full);
    let failures: Vec<_> = [("render", full.markdown), ("projection", projected.markdown), ("diff", diff.text)]
        .into_iter()
        .filter_map(|(surface, output)| {
            (output.len() > budget || output.chars().count() > budget).then_some((surface, output.len()))
        })
        .collect();
    assert!(failures.is_empty(), "{budget}-byte budget exceeded by {failures:?}");
}

#[test]
fn malformed_and_oversized_ndjson_recover_at_next_line() {
    let driver = Arc::new(Driver::default());
    let mut live = Live::new(ComputerEngine::with_memory_journal(driver));
    let mut oversized = request("must-not-dispatch", "health", Value::Null);
    oversized.pop();
    oversized.resize(4 * 1024 * 1024 + 1, b' ');
    oversized.push(b'\n');
    let too_nested = format!(
        "{{\"request_id\":\"nested\",\"method\":\"health\",\"params\":{}0{}}}\n",
        "[".repeat(160),
        "]".repeat(160)
    );
    let cases = [
        (b"{\"request_id\":\"truncated\",\"method\":\n".to_vec(), "invalid NDJSON"),
        (b"not json\n".to_vec(), "invalid NDJSON"),
        (b"{\"request_id\":\"\",\"method\":\"health\"}\n".to_vec(), "non-empty"),
        (b"\xff\xfe\n".to_vec(), "UTF-8"),
        (b"{\"request_id\":\"a\0b\",\"method\":\"health\"}\n".to_vec(), "invalid NDJSON"),
        (too_nested.into_bytes(), "invalid NDJSON"),
        (oversized, "1048576-byte limit"),
    ];
    for (i, (mut bad, expected)) in cases.into_iter().enumerate() {
        let recovery = format!("recovery-{i}");
        bad.extend(request(&recovery, "health", Value::Null));
        live.raw(bad);
        let ServerMessage::ProtocolError { message } = live.next() else { panic!("case {i} was not rejected") };
        assert!(message.contains(expected) && message.len() < 512, "case {i}: {message}");
        assert_eq!(check(live.reply(&recovery))["protocol_version"], 1);
    }
    shutdown(&mut live);
    live.finish();
}

struct Standalone {
    child: Child,
    stdout: mpsc::Receiver<io::Result<Vec<u8>>>,
    stderr: mpsc::Receiver<io::Result<Vec<u8>>>,
}

impl Standalone {
    fn spawn(home: &Path, args: &[&str]) -> Self {
        #[allow(clippy::disallowed_methods, reason = "optional cross-compiled test binary override")]
        let bin = std::env::var("COMPUTAH_TEST_BIN")
            .or_else(|_| std::env::var("COMPUTAH_TEST_BIN"))
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_computah").to_string());
        let mut child = check(
            Command::new(bin)
                .args(args)
                .env_clear()
                .env("HOME", home)
                .env("USERPROFILE", home)
                .env("LOCALAPPDATA", home)
                .env("COMPUTAH_JOURNAL_DIR", home.join("journal"))
                .env("COMPUTAH_IDLE_EXIT_SECS", "0")
                .current_dir(home)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn(),
        );
        let (lines, stdout) = mpsc::channel();
        let stream = child.stdout.take().unwrap_or_else(|| panic!("no child stdout"));
        thread::spawn(move || {
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = Vec::new();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) => break,
                    Ok(_) if lines.send(Ok(line)).is_err() => break,
                    Ok(_) => {}
                    Err(err) => {
                        drop(lines.send(Err(err)));
                        break;
                    }
                }
            }
        });
        let (errors, stderr) = mpsc::channel();
        let mut stream = child.stderr.take().unwrap_or_else(|| panic!("no child stderr"));
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = stream.read_to_end(&mut bytes).map(|_| bytes);
            drop(errors.send(result));
        });
        Self { child, stdout, stderr }
    }

    fn line(&self) -> Vec<u8> {
        check(check(self.stdout.recv_timeout(DEADLINE)))
    }

    fn call(&mut self, method: &str) -> Value {
        let stdin = self.child.stdin.as_mut().unwrap_or_else(|| panic!("no child stdin"));
        check(stdin.write_all(&request(method, method, Value::Null)));
        check(response(parse_line(&self.line()), method))
    }

    fn finish(&mut self, budget: Duration) -> ExitStatus {
        let deadline = Instant::now() + budget;
        let status = loop {
            if let Some(status) = check(self.child.try_wait()) {
                break status;
            }
            assert!(Instant::now() < deadline, "standalone process did not exit within {budget:?}");
            thread::sleep(Duration::from_millis(5));
        };
        let stderr = check(check(self.stderr.recv_timeout(DEADLINE)));
        assert!(stderr.is_empty(), "unexpected standalone stderr: {}", String::from_utf8_lossy(&stderr));
        assert!(
            matches!(self.stdout.recv_timeout(DEADLINE), Err(mpsc::RecvTimeoutError::Disconnected)),
            "unexpected extra standalone stdout"
        );
        status
    }
}

impl Drop for Standalone {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            drop(self.child.kill());
            drop(self.child.wait());
        }
    }
}

#[test]
fn compiled_cli_runs_without_the_host_or_a_javascript_runtime() {
    let _exclusive_fds = FD_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let scratch = Scratch::new();
    let mut self_test = Standalone::spawn(&scratch.0, &["--self-test"]);
    let json: Value = check(serde_json::from_slice(&self_test.line()));
    assert!(json.get("protocolVersion").is_none());
    let report: SelfTestReport = decode(json);
    assert_eq!(report.protocol_version, 1);
    assert_eq!(report.platform, std::env::consts::OS);
    let status = self_test.finish(DEADLINE);
    // Linux without a desktop may correctly report unsupported, while CLI control still works.
    assert_eq!(status.code(), Some(i32::from(!report.ok)));

    let mut health = Standalone::spawn(&scratch.0, &["health"]);
    let reply = check(response(parse_line(&health.line()), "cli-1"));
    assert_eq!(reply["protocol_version"], 1);
    assert_eq!(reply["ok"], true);
    assert!(health.finish(DEADLINE).success());

    let mut daemon = Standalone::spawn(&scratch.0, &[]);
    let health = daemon.call("health");
    assert_eq!(health["protocol_version"], 1);
    assert_eq!(health["pid"], daemon.child.id());
    let status = daemon.call("status");
    assert_eq!(status["protocol_version"], 1);
    assert_eq!(status["active_leases"], 0);
    assert_eq!(daemon.call("shutdown"), json!({"ok": true, "shutdown": true}));
    assert!(daemon.finish(DEADLINE).success());
}

#[cfg(unix)]
#[test]
#[allow(unsafe_code, reason = "send SIGTERM to this test's own standalone child")]
fn sigterm_exits_idle_native_daemon_with_stdin_still_open() {
    let _exclusive_fds = FD_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let scratch = Scratch::new();
    let mut daemon = Standalone::spawn(&scratch.0, &[]);
    assert_eq!(daemon.call("health")["idle"], true);
    let pid = check(libc::pid_t::try_from(daemon.child.id()));
    let signaled = Instant::now();
    // SAFETY: The PID is positive and belongs to the unreaped child this test just started.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    assert_eq!(parse_line(&daemon.line()), ServerMessage::Event(AsyncEvent::ShutdownAck));
    assert!(daemon.finish(DEADLINE.saturating_sub(signaled.elapsed())).success());
    let elapsed = signaled.elapsed();
    assert!(elapsed < DEADLINE);
    eprintln!("standalone SIGTERM: clean exit in {:.3} s", elapsed.as_secs_f64());
}
