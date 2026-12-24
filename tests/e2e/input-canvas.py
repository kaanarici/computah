"""Run on an isolated Mac desktop with AX and screen recording access.
Run tests/fixtures/macos/build.sh canvas. Place the driver executable (named head) next to
Canvas.app in tests/fixtures/macos/build.
Run python3 ../../../e2e/input-canvas.py there. The test owns the desktop and kills
or suspends only its own driver. Keep the logs and the screenshot.
"""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

CANVAS = "./Canvas.app/Contents/MacOS/Canvas"


def start():
    return subprocess.Popen(["./head", "--no-shared-daemon"], stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, text=True)


def send(p, method, **params):
    print(json.dumps(dict(request_id=method, method=method, params=params)), file=p.stdin, flush=True)


def receive(p, method):
    for line in p.stdout:
        msg = json.loads(line)
        if msg.get("request_id") == method:
            return msg.get("result", msg.get("error"))
    raise RuntimeError("driver exited")


def rpc(p, method, **params):
    send(p, method, **params)
    return receive(p, method)


def until(check, seconds=2):
    deadline = time.monotonic() + seconds
    while not check():
        if time.monotonic() >= deadline:
            raise AssertionError("receiver timeout")
        time.sleep(.01)


def run(case):
    path = Path(f"{case}.log")
    with path.open("w") as out:
        options = {"secure": ["--secure"], "error": ["--resize"]}
        app = subprocess.Popen([CANVAS] + options.get(case, []), stdout=out)
    helper = start()
    try:
        until(lambda: path.read_text().startswith("ready"))
        wid = int(path.read_text().split()[1])
        time.sleep(.65)
        lease = rpc(helper, "start", pid=app.pid, window_id=wid, reset_user_stop=True)
        assert "lease_id" in lease, lease
        lid = lease["lease_id"]
        fg = rpc(helper, "foreground", lease_id=lid, window_id=wid, reason="canvas input test")
        assert fg.get("active"), fg
        view = rpc(helper, "observe", lease_id=lid, window_id=wid, include_screenshot=True)
        assert "snapshot_id" in view, str(view)[:300]
        sx, sy = view["scale_x"], view["scale_y"]
        move = dict(op="mouseMove", x=95/sx, y=260/sy)
        hold = [move, dict(op="keyDown", key="space"), dict(op="mouseDown")]
        events = hold + [dict(op="wait", ms=3800), dict(op="mouseMoveBy", dx=300/sx, dy=0)]
        if case == "after":
            events = hold + [
                dict(op="mouseMove", x=345/sx, y=260/sy, control=dict(x=220/sx, y=45/sy), ms=500),
                dict(op="mouseMoveBy", dx=100/sx, dy=70/sy, ms=180),
                dict(op="mouseUp"), dict(op="keyUp", key="space"),
                dict(op="keyDown", key="shift"), dict(op="mouseDown", button="middle"),
                dict(op="mouseMove", x=630/sx, y=330/sy, ms=300),
                dict(op="mouseUp", button="middle"), dict(op="keyUp", key="shift"),
                dict(op="magnify", amount=.25), dict(op="rotate", degrees=30),
                dict(op="smartZoom"), dict(op="swipe", direction="left")]
        elif case == "error":
            events = hold + [dict(op="wait", ms=150), dict(op="mouseMoveBy", dx=350/sx, dy=0)]
        elif case == "implicit":
            events = hold + [dict(op="wait", ms=150)]
        elif case == "secure":
            events = [dict(op="keyDown", key="a")]
        send(helper, "act", lease_id=lid, snapshot_id=view["snapshot_id"],
             delivery_mode="foreground", kind=dict(action="input", events=events))
        if case in ("after", "secure"):
            result = receive(helper, "act")
            print(case, str(result)[:400], flush=True)
            time.sleep(.4)
            if case != "secure":
                subprocess.run(["screencapture", "-x", "-l", str(wid), case + ".png"], check=True)
            lines = path.read_text().splitlines()[1:]
            if case == "secure":
                assert result.get("code") in ("password_field", "secure_input", "secure_input_active"), result
                assert not any("FAIL" in line or "keyDown" in line for line in lines)
            else:
                assert result.get("effect") == "unverifiable", result
                for label in ("down 0", "up 0", "keyDown 49", "keyUp 49", "down 2", "up 2",
                              "magnify 0.25", "rotate 30", "smartZoom", "swipe "):
                    assert any(line.startswith(label) for line in lines), label
                points = [line.split() for line in lines if line.startswith("drag ")]
                assert any(int(p[2]) < 160 and "k49" in p[4] for p in points)
                assert any(abs(int(p[1])-445) <= 2 and "k49" in p[4] for p in points)
                assert any("shift=true" in p and "b2" in p[4] for p in points)
                assert lines[-1] == "OS clear held="
        else:
            until(lambda: "held=b0,k49" in path.read_text())
            started = time.monotonic()
            if case == "kill":
                helper.kill()
            elif case == "timeout":
                os.kill(helper.pid, signal.SIGSTOP)
            elif case == "escape":
                subprocess.run([CANVAS, "--escape"], check=True)
            elif case == "revoke":
                send(helper, "update_permissions", permission_fingerprint="changed")
            elif case == "stop":
                send(helper, "stop", lease_id=lid)
            elif case not in ("implicit", "error"):
                raise ValueError(case)
            until(lambda: "keyUp 49" in path.read_text() and "up 0" in path.read_text(), 6 if case == "timeout" else 1)
            until(lambda: "OS clear held=" in path.read_text(), .5)
            print(case, round(time.monotonic()-started, 3), path.read_text(), flush=True)
            assert path.read_text().rstrip().endswith("held=") and "drag " not in path.read_text()
            if case not in ("kill", "timeout"):
                result = receive(helper, "act")
                if case == "error":
                    assert result.get("effect") == "refused" and result.get("code") == "covered_target", result
                elif case == "implicit":
                    assert result.get("effect") == "unverifiable", result
                else:
                    assert result.get("code") == "lease_revoked", result
        print(case, "PASS", flush=True)
    finally:
        if case == "timeout":
            helper.kill()
        if helper.poll() is None:
            send(helper, "shutdown")
        helper.wait(timeout=6)
        app.terminate()
        app.wait(timeout=3)


for case in sys.argv[1:] or ["after", "implicit", "error", "stop", "revoke", "escape", "kill", "timeout", "secure"]:
    run(case)
    time.sleep(1)
