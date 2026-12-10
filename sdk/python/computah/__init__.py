"""Zero-dependency Python client for the native `computah` NDJSON stdio driver."""

from __future__ import annotations

import collections
import json
import os
import queue
import shutil
import subprocess
import threading
import time
from pathlib import Path
from typing import Any

EXPECTED_PROTOCOL_VERSION = 1
MAX_RETAINED_EVENTS = 256


class ComputahError(RuntimeError):
    """Structured error returned by the native `computah` driver."""

    def __init__(self, message: str, *, code: str = "driver_error", refusal: str | None = None) -> None:
        super().__init__(message)
        self.code = code
        self.refusal = refusal


def resolve_binary(explicit: str | os.PathLike[str] | None = None) -> str:
    """Locate the native `computah` binary from explicit arg, env, repo build, or PATH."""
    if explicit:
        p = Path(explicit)
        if p.is_file():
            return str(p)
        raise FileNotFoundError(f"computah binary not found at {p}")

    env_bin = os.environ.get("COMPUTAH_BIN", "").strip()
    if env_bin and Path(env_bin).is_file():
        return env_bin

    exe = "computah.exe" if os.name == "nt" else "computah"
    repo_root = Path(__file__).resolve().parents[3]
    for rel in (
        Path("target") / "release" / exe,
        Path("target") / "release-quick" / exe,
        Path("target") / "debug" / exe,
    ):
        cand = repo_root / rel
        if cand.is_file():
            return str(cand)

    found = shutil.which(exe) or shutil.which("computah")
    if found:
        return found
    raise FileNotFoundError(
        "Could not locate the native `computah` binary. Build it with `cargo build --release` "
        "or pass `binary=...` / set `COMPUTAH_BIN`."
    )


class ComputahClient:
    """Thread-safe persistent stdio NDJSON client with protocol verification and explicit restart."""

    def __init__(
        self,
        binary: str | os.PathLike[str] | None = None,
        *,
        timeout: float = 15.0,
        verify_protocol: bool = True,
    ) -> None:
        self._binary = resolve_binary(binary)
        self._timeout = timeout
        self._verify_protocol = verify_protocol
        self._proc: subprocess.Popen[str] | None = None
        self._stdout_queue: queue.Queue[str | None] = queue.Queue()
        self._lock = threading.Lock()
        self._req_seq = 0
        self._events: collections.deque[dict[str, Any]] = collections.deque(maxlen=MAX_RETAINED_EVENTS)
        self._protocol_verified = False
        self._ever_started = False
        self._needs_restart = False

    def __enter__(self) -> "ComputahClient":
        self._ensure_started()
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    @property
    def events(self) -> list[dict[str, Any]]:
        """Recent async push events received from the driver (bounded to the latest 256 events)."""
        return list(self._events)

    def restart(self) -> None:
        """Explicitly stop any running helper and start a fresh helper process (invalidates prior leases)."""
        with self._lock:
            self._kill_locked()
            self._needs_restart = False
            self._ever_started = False
            self._ensure_started()

    def _ensure_started(self) -> subprocess.Popen[str]:
        if self._proc is not None and self._proc.poll() is None:
            return self._proc
        if self._needs_restart or (self._ever_started and self._proc is None):
            raise ComputahError(
                "computah helper exited or timed out (previous leases are invalid); call restart() to launch a new helper",
                code="helper_exited",
            )
        if self._ever_started and self._proc is not None and self._proc.poll() is not None:
            self._kill_locked()
            self._needs_restart = True
            raise ComputahError(
                "computah helper exited unexpectedly (previous leases are invalid); call restart() to launch a new helper",
                code="helper_exited",
            )
        creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        proc = subprocess.Popen(
            [self._binary],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
            creationflags=creationflags,
        )
        self._proc = proc
        self._ever_started = True
        self._needs_restart = False
        q: queue.Queue[str | None] = queue.Queue()
        self._stdout_queue = q
        self._stderr_chunks: collections.deque[str] = collections.deque()
        self._stderr_bytes = 0
        self._stderr_lock = threading.Lock()

        def _pump_stdout(stream: Any, out_q: queue.Queue[str | None]) -> None:
            try:
                for raw_line in stream:
                    out_q.put(raw_line)
            except Exception:
                pass
            finally:
                out_q.put(None)

        def _pump_stderr(stream: Any) -> None:
            try:
                while True:
                    chunk = stream.read(4096)
                    if not chunk:
                        break
                    with self._stderr_lock:
                        self._stderr_chunks.append(chunk)
                        self._stderr_bytes += len(chunk)
                        while self._stderr_bytes > 4096 and len(self._stderr_chunks) > 1:
                            dropped = self._stderr_chunks.popleft()
                            self._stderr_bytes -= len(dropped)
            except Exception:
                pass

        if proc.stdout is not None:
            t = threading.Thread(target=_pump_stdout, args=(proc.stdout, q), daemon=True)
            t.start()
        if proc.stderr is not None:
            te = threading.Thread(target=_pump_stderr, args=(proc.stderr,), daemon=True)
            te.start()

        self._protocol_verified = False
        if self._verify_protocol:
            info = self._request_locked("status", {})
            ver = info.get("protocol_version") if isinstance(info, dict) else None
            if ver != EXPECTED_PROTOCOL_VERSION:
                self._kill_locked()
                raise ComputahError(
                    f"helper protocol version {ver!r} is incompatible with this SDK "
                    f"(expected {EXPECTED_PROTOCOL_VERSION})",
                    code="protocol_mismatch",
                )
            self._protocol_verified = True
        return proc

    def _request_locked(self, method: str, params: dict[str, Any]) -> Any:
        proc = self._proc
        if proc is None or proc.poll() is not None or proc.stdin is None or proc.stdout is None:
            raise ComputahError("computah helper process is not running", code="helper_exited")

        self._req_seq += 1
        req_id = f"py-{self._req_seq}"
        line = json.dumps({"request_id": req_id, "method": method, "params": params}, separators=(",", ":"))
        try:
            proc.stdin.write(line + "\n")
            proc.stdin.flush()
        except OSError as exc:
            self._kill_locked()
            raise ComputahError(f"failed writing request to helper: {exc}", code="io_error") from exc

        deadline = time.monotonic() + max(0.05, float(self._timeout))
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                self._kill_locked()
                self._needs_restart = True
                raise ComputahError(
                    f"computah RPC {method!r} timed out after {self._timeout}s",
                    code="timeout",
                )
            try:
                raw = self._stdout_queue.get(timeout=remaining)
            except queue.Empty:
                self._kill_locked()
                self._needs_restart = True
                raise ComputahError(
                    f"computah RPC {method!r} timed out after {self._timeout}s",
                    code="timeout",
                ) from None
            if raw is None or not raw:
                with self._stderr_lock:
                    stderr_tail = "".join(self._stderr_chunks)[-4096:].strip()
                self._kill_locked()
                self._needs_restart = True
                msg = f"computah helper closed stdout during {method}"
                if stderr_tail:
                    msg += f": {stderr_tail}"
                raise ComputahError(msg, code="helper_exited")
            msg_obj = json.loads(raw)
            msg_type = msg_obj.get("type")
            if msg_type == "event":
                self._events.append(msg_obj)
                continue
            if msg_type == "protocol_error":
                raise ComputahError(str(msg_obj.get("message", "protocol error")), code="protocol_error")
            if msg_type == "result" and msg_obj.get("request_id") == req_id:
                if msg_obj.get("ok"):
                    return msg_obj.get("result")
                err = msg_obj.get("error") or {}
                raise ComputahError(
                    str(err.get("message", f"{method} failed")),
                    code=str(err.get("code", "driver_error")),
                    refusal=err.get("refusal"),
                )

    def request(self, method: str, params: dict[str, Any] | None = None) -> Any:
        with self._lock:
            self._ensure_started()
            return self._request_locked(method, params or {})

    def status(self) -> dict[str, Any]:
        return self.request("status")

    def health(self) -> dict[str, Any]:
        return self.request("health")

    def displays(self) -> list[dict[str, Any]]:
        return self.request("displays")

    def apps(self) -> list[dict[str, Any]]:
        return self.request("apps")

    def windows(
        self,
        *,
        pid: int | None = None,
        app_id: str | None = None,
        lease_id: str | None = None,
    ) -> list[dict[str, Any]]:
        params: dict[str, Any] = {}
        if pid is not None:
            params["pid"] = pid
        if app_id is not None:
            params["app_id"] = app_id
        if lease_id is not None:
            params["lease_id"] = lease_id
        return self.request("windows", params)

    def start(
        self,
        *,
        app_id: str | None = None,
        pid: int | None = None,
        session_id: str = "python",
        launch_if_closed: bool = False,
        reset_user_stop: bool = False,
    ) -> dict[str, Any]:
        params: dict[str, Any] = {
            "session_id": session_id,
            "launch_if_closed": launch_if_closed,
            "reset_user_stop": reset_user_stop,
        }
        if app_id is not None:
            params["app_id"] = app_id
        if pid is not None:
            params["pid"] = pid
        return self.request("start", params)

    def observe(
        self,
        lease_id: str,
        *,
        window_id: int | str | None = None,
        surface: str = "window",
        query: str | None = None,
        whole: bool = False,
        disable_diffing: bool = False,
        include_screenshot: bool = False,
    ) -> dict[str, Any]:
        params: dict[str, Any] = {
            "lease_id": lease_id,
            "surface": surface,
            "whole": whole,
            "disable_diffing": disable_diffing,
            "include_screenshot": include_screenshot,
        }
        if window_id is not None:
            params["window_id"] = window_id
        if query is not None:
            params["query"] = query
        return self.request("observe", params)

    def act(
        self,
        lease_id: str,
        snapshot_id: str,
        action: dict[str, Any],
        *,
        delivery_mode: str = "background",
    ) -> dict[str, Any]:
        return self.request(
            "act",
            {
                "lease_id": lease_id,
                "snapshot_id": snapshot_id,
                "delivery_mode": delivery_mode,
                "kind": action,
            },
        )

    def foreground(self, lease_id: str, *, reason: str = "automation", max_duration_ms: int | None = None) -> dict[str, Any]:
        params: dict[str, Any] = {"lease_id": lease_id, "reason": reason}
        if max_duration_ms is not None:
            params["max_duration_ms"] = max_duration_ms
        return self.request("foreground", params)

    def end_foreground(self, lease_id: str, *, foreground_id: str | None = None) -> dict[str, Any]:
        params: dict[str, Any] = {"lease_id": lease_id}
        if foreground_id is not None:
            params["foreground_id"] = foreground_id
        return self.request("end_foreground", params)

    def preview(
        self,
        lease_id: str,
        *,
        window_id: int | str | None = None,
        max_side: int | None = None,
        if_changed_hash: str | None = None,
    ) -> dict[str, Any]:
        params: dict[str, Any] = {"lease_id": lease_id}
        if window_id is not None:
            params["window_id"] = window_id
        if max_side is not None:
            params["max_side"] = max_side
        if if_changed_hash is not None:
            params["if_changed_hash"] = if_changed_hash
        return self.request("preview", params)

    def create_display(
        self,
        *,
        width: int = 1920,
        height: int = 1080,
        hi_dpi: bool = True,
        name: str | None = None,
    ) -> dict[str, Any]:
        params: dict[str, Any] = {"width": width, "height": height, "hi_dpi": hi_dpi}
        if name is not None:
            params["name"] = name
        return self.request("create_display", params)

    def remove_display(self, display_id: int) -> dict[str, Any]:
        return self.request("remove_display", {"display_id": display_id})

    def stop(self, lease_id: str, *, reason: str = "done") -> dict[str, Any]:
        return self.request("stop", {"lease_id": lease_id, "reason": reason})

    def _kill_locked(self) -> None:
        proc = self._proc
        self._proc = None
        if proc is None:
            return
        if proc.stdin is not None:
            try:
                proc.stdin.close()
            except OSError:
                pass
        # Terminate/kill and reap the child BEFORE closing stdout/stderr so background reader
        # threads hit EOF immediately instead of blocking `stream.close()` in CPython.
        if proc.poll() is None:
            try:
                proc.terminate()
            except OSError:
                pass
            try:
                proc.wait(timeout=0.5)
            except subprocess.TimeoutExpired:
                try:
                    proc.kill()
                except OSError:
                    pass
                try:
                    proc.wait(timeout=1.0)
                except subprocess.TimeoutExpired:
                    pass
        for stream in (proc.stdout, proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass

    def close(self) -> None:
        with self._lock:
            if self._proc is not None and self._proc.poll() is None:
                try:
                    self._request_locked("shutdown", {})
                except ComputahError:
                    pass
            self._kill_locked()


__all__ = ["ComputahClient", "ComputahError", "EXPECTED_PROTOCOL_VERSION", "resolve_binary"]
