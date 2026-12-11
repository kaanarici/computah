#!/usr/bin/env python3
"""Run Cua Driver Bench v2 trials of one computah commit on a fresh VM and bring every output home.

  bench/run/run.py --os linux --commit HEAD --model claude-sonnet-5-5 --key-file KEY cdb-g02-foreground ir-01-r1-background

Linux and Windows run on a Boat Ubuntu 24.04 VM (Windows under its KVM); macOS on this Mac, in one local Lume macOS 26
VM at a time. The host builds the commit, stages it as the bench's `computah` driver scoped to each task's target apps,
and runs the probe, then each task with its stock task file (see remote.sh). Whatever happens, out/ is copied home
before the VM is deleted, and report.py turns it into bench/results/<run>/summary.md: a grade per trial, or
infra_error with its cause. KEY is an Anthropic API key file, never printed. Task names are the bench's, without the OS prefix (windows-/macos- is added).
"""
from __future__ import annotations

import argparse
import json
import os
import platform
import shlex
import shutil
import subprocess
import sys
import tarfile
import time
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
BOAT = os.environ.get("BOAT_BIN", str(Path.home() / ".ascii/bin/boat"))
PREFIX = {"linux": "", "windows": "windows-", "macos": "macos-"}


def git(*args: str) -> str:
    return subprocess.run(["git", "-C", str(REPO), *args], check=True, capture_output=True, text=True).stdout.strip()


def log(msg: str) -> None:
    print(f"{datetime.now(timezone.utc):%H:%M:%S} {msg}", file=sys.stderr, flush=True)


def jsonl(text: str) -> list[dict]:
    out = []
    for line in text.splitlines():
        try:
            frame = json.loads(line)
        except ValueError:
            continue
        if isinstance(frame, dict):
            out.append(frame)
    return out


class Boat:
    """A Boat VM driven over its HTTPS API (exec, files), so no SSH port is needed."""

    root = "/home/user/benchrun"

    def __init__(self, name: str, machine: str, snapshot: str | None, ttl_s: int):
        self.name, self.machine, self.snapshot, self.ttl_s = name, machine, snapshot, ttl_s
        self.id: str | None = None

    def _boat(self, *args: str, timeout: int = 300) -> subprocess.CompletedProcess:
        return subprocess.run([BOAT, *args, "--no-update"], capture_output=True, text=True, timeout=timeout)

    def create(self) -> dict:
        billing = jsonl(self._boat("billing", "--json").stdout)
        limits = next((f["limits"] for f in billing if isinstance(f.get("limits"), dict)), {})
        if not limits.get("canStart") or float(limits.get("nextStartDollars") or 0) > 0:
            raise RuntimeError(f"Boat won't start a VM at no extra cost: {limits.get('blockedReason')}")
        args = ["new", "--json", "--name", self.name, "--type", self.machine, "--ttl", str(self.ttl_s)]
        if self.snapshot:
            args += ["--from", self.snapshot]
        done = self._boat(*args, timeout=900)
        frames = jsonl(done.stdout + "\n" + done.stderr)
        self.id = next((f["id"] for f in frames if f.get("event") == "created"), None) or next(
            (f["id"] for f in frames if isinstance(f.get("id"), str)), None)
        if done.returncode or not self.id:
            raise RuntimeError(f"boat new failed: {(done.stderr or done.stdout)[-500:]}")
        return {"host": "boat", "vm": self.id, "type": self.machine, "snapshot": self.snapshot or "boat default image"}

    def sh(self, script: str, timeout: int = 120) -> tuple[int, str]:
        done = self._boat("exec", "--json", "--timeout", str(timeout), self.id, "--", "bash", "-lc", script,
                          timeout=timeout + 60)
        frame = next((f for f in jsonl(done.stdout) if "exitCode" in f), None)
        if frame is None:
            return 255, (done.stderr or done.stdout)[-500:]
        return frame.get("exitCode") or 0, frame.get("stdout", "") + frame.get("stderr", "")

    def put(self, local: Path, remote: str) -> None:
        done = self._boat("files", "put", self.id, str(local), remote, timeout=1800)
        if done.returncode:
            raise RuntimeError(f"boat files put {local.name} failed: {done.stderr[-300:]}")

    def get(self, remote: str, local: Path) -> None:
        done = self._boat("files", "get", self.id, remote, str(local), timeout=3600)
        if done.returncode:
            raise RuntimeError(f"boat files get {remote} failed: {done.stderr[-300:]}")

    def delete(self) -> None:
        if self.id:
            self._boat("delete", "--yes", self.id, timeout=300)


class Local:
    """This Mac: agent-env runs here and boots the macOS VM in Lume. The work folder persists (bench checkout, venv);
    each run starts with an empty out/."""

    def __init__(self) -> None:
        self.root = str(Path.home() / ".cache/computah-bench/macos")
        self.id: str | None = None

    def create(self) -> dict:
        if shutil.disk_usage(Path.home()).free < 25 * 2**30:
            raise RuntimeError("under 25 GiB free; a macOS 26 Lume VM needs room for its disk")
        Path(self.root).mkdir(parents=True, exist_ok=True)
        for old in ("out", "out.tgz", "src", "payload", "harness"):
            subprocess.run(["rm", "-rf", f"{self.root}/{old}"], check=True)
        self.id = "local"
        return {"host": "local", "vm": "lume macos-26", "machine": platform.node()}

    def sh(self, script: str, timeout: int = 120) -> tuple[int, str]:
        try:
            done = subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            return 124, "timed out"
        return done.returncode, done.stdout + done.stderr

    def put(self, local: Path, remote: str) -> None:
        shutil.copy(local, remote)

    def get(self, remote: str, local: Path) -> None:
        shutil.copy(remote, local)

    def delete(self) -> None:
        pass


def harness_tgz(path: Path) -> None:
    with tarfile.open(path, "w:gz") as tar:
        for f in sorted(HERE.rglob("*")):
            if f.is_file() and "__pycache__" not in f.parts:
                tar.add(f, arcname=str(f.relative_to(HERE)))


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("tasks", nargs="*", help="bench task names, e.g. cdb-g02-foreground ir-01-r1-background")
    ap.add_argument("--os", required=True, choices=["linux", "windows", "macos"])
    ap.add_argument("--commit", default="HEAD", help="computah commit in this repo (default HEAD)")
    ap.add_argument("--model", default="claude-sonnet-5-5")
    ap.add_argument("--key-file", type=Path, default=os.environ.get("COMPUTAH_BENCH_KEY_FILE"),
                    help="Anthropic API key file (or $COMPUTAH_BENCH_KEY_FILE)")
    ap.add_argument("--snapshot", help="Boat snapshot to start from (default: win11-base on Windows, none on Linux)")
    ap.add_argument("--hours", type=float, default=4.0, help="wall-clock budget before the run is stopped")
    ap.add_argument("--keep", action="store_true", help="stop, rather than delete, the VM afterwards")
    ap.add_argument("--out", type=Path, help="results folder (default bench/results/<utc>-<os>-<sha>)")
    a = ap.parse_args()
    if not a.key_file or not Path(a.key_file).is_file():
        sys.exit("--key-file (an Anthropic API key file) is required")

    sha = git("rev-parse", f"{a.commit}^{{commit}}")
    tasks = [t if t.startswith(PREFIX[a.os]) else PREFIX[a.os] + t for t in a.tasks]
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    res = a.out or REPO / "bench" / "results" / f"{stamp}-{a.os}-{sha[:7]}"
    res.mkdir(parents=True, exist_ok=True)
    harness_dirty = bool(git("status", "--porcelain", "--", str(HERE.relative_to(REPO))))
    lock = dict(line.split("=", 1) for line in (HERE / "lock.env").read_text().split())
    meta = {"started": stamp, "os": a.os, "commit": sha, "model": a.model, "tasks": tasks,
            "harness": f"{git('rev-parse', 'HEAD')[:12]}{'+dirty' if harness_dirty else ''} (bench/run)",
            "bench": f"{lock['BENCH_REPO']}@{lock['BENCH_COMMIT'][:12]}", "agentenv": lock["AGENTENV_VERSION"]}
    snapshot = a.snapshot if a.snapshot is not None else ("win11-base" if a.os == "windows" else None)
    host = Local() if a.os == "macos" else Boat(
        f"computah-bench-{a.os}-{sha[:7]}", "large", snapshot or None, int(a.hours * 3600) + 1800)
    root = host.root

    src, harness = res / "src.tgz", res / "harness.tgz"
    subprocess.run(["git", "-C", str(REPO), "archive", "--format=tar.gz", "-o", str(src), sha], check=True)
    harness_tgz(harness)
    status = 1
    try:
        log(f"creating {a.os} VM")
        meta["vm"] = host.create()
        (res / "meta.json").write_text(json.dumps(meta, indent=1) + "\n")
        log(f"VM {host.id}; uploading")
        host.sh(f"mkdir -p {root}")
        host.put(src, f"{root}/src.tgz")
        host.put(harness, f"{root}/harness.tgz")
        host.put(Path(a.key_file), f"{root}/key")
        cmd = shlex.join(["bash", f"{root}/harness/remote.sh", a.os, a.model, *tasks])
        rc, out = host.sh(f"cd {root} && chmod 600 key && mkdir -p harness && tar -xzf harness.tgz -C harness && "
                          f"($(command -v setsid) nohup {cmd} </dev/null >/dev/null 2>&1 &) && echo started")
        if rc:
            raise RuntimeError(f"could not start remote.sh: {out}")
        deadline, seen = time.time() + a.hours * 3600, 0
        while True:
            time.sleep(60)
            rc, out = host.sh(f"cat {root}/out/exit 2>/dev/null || echo RUNNING; wc -l < {root}/out/remote.log; "
                              f"tail -n +{seen + 1} {root}/out/remote.log | grep -E '^[0-9]{{4}}-' | tail -20")
            lines = out.splitlines()
            if rc or len(lines) < 2:
                log(f"poll failed ({rc}): {out[-200:]}")
                continue
            for line in lines[2:]:
                log(f"  {line}")
            seen = int(lines[1].strip()) if lines[1].strip().isdigit() else seen
            if lines[0] != "RUNNING":
                status = int(lines[0]) if lines[0].isdigit() else 1
                break
            if time.time() > deadline:
                log("out of time; stopping the remote run")
                host.sh(f"pkill -TERM -f '{root}/harness/remote.sh'; sleep 90; true", timeout=200)
                break
    except (Exception, KeyboardInterrupt) as e:
        log(f"run stopped: {type(e).__name__}: {e}")
        meta["harness_error"] = f"{type(e).__name__}: {e}"
    finally:
        if host.id:
            log("copying outputs off the VM")
            try:
                host.sh(f"rm -f {root}/key {root}/model.env; tar -czf {root}/out.tgz -C {root} out", timeout=600)
                host.get(f"{root}/out.tgz", res / "out.tgz")
                with tarfile.open(res / "out.tgz") as tar:
                    tar.extractall(res, filter="data")
            except Exception as e:  # noqa: BLE001 - recorded, and the VM still goes
                meta["copy_error"] = f"{type(e).__name__}: {e}"
                log(f"copy failed: {e}")
            if a.keep and isinstance(host, Boat):
                host._boat("stop", host.id)
            else:
                host.delete()
            log(f"VM {host.id} {'stopped' if a.keep else 'deleted'}")
        meta["ended"] = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        (res / "meta.json").write_text(json.dumps(meta, indent=1) + "\n")
        src.unlink(missing_ok=True)
        harness.unlink(missing_ok=True)
    report = subprocess.run([sys.executable, str(HERE / "report.py"), str(res)])
    print(res)
    return status or report.returncode


if __name__ == "__main__":
    sys.exit(main())
