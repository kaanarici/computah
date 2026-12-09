import os
import stat
import sys
import tempfile
import time
import unittest
from pathlib import Path

from computah import ComputahClient, ComputahError, EXPECTED_PROTOCOL_VERSION, resolve_binary


class TestComputahPythonSdk(unittest.TestCase):
    def test_live_status_displays_and_apps(self) -> None:
        binary = resolve_binary()
        with ComputahClient(binary) as client:
            st = client.status()
            self.assertEqual(st["protocol_version"], EXPECTED_PROTOCOL_VERSION)
            self.assertTrue(st["ok"])
            displays = client.displays()
            self.assertIsInstance(displays, list)
            apps = client.apps()
            self.assertIsInstance(apps, list)

    def test_blocked_app_raises_structured_error(self) -> None:
        with ComputahClient() as client:
            with self.assertRaises(ComputahError) as ctx:
                client.start(app_id="com.apple.keychainaccess", launch_if_closed=True)
            self.assertEqual(ctx.exception.refusal, "blocked_app")

    @unittest.skipIf(sys.platform == "win32", "POSIX executable stub script")
    def test_protocol_mismatch_and_timeout_never_deadlock(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bad_proto = Path(td) / "bad_proto.py"
            bad_proto.write_text(
                f"#!{sys.executable}\n"
                "import json, sys\n"
                "req = json.loads(sys.stdin.readline())\n"
                "print(json.dumps({'type':'result','request_id':req['request_id'],'ok':True,'result':{'protocol_version':999}}), flush=True)\n"
            )
            bad_proto.chmod(bad_proto.stat().st_mode | stat.S_IXUSR)
            with self.assertRaises(ComputahError) as ctx:
                client = ComputahClient(bad_proto, timeout=1.0)
                client.status()
            self.assertEqual(ctx.exception.code, "protocol_mismatch")

            slow_stub = Path(td) / "slow_stub.py"
            pid_file = Path(td) / "slow.pid"
            slow_stub.write_text(
                f"#!{sys.executable}\n"
                "import os, sys, time\n"
                f"open({str(pid_file)!r}, 'w').write(str(os.getpid()))\n"
                "sys.stdin.readline()\n"
                "time.sleep(30)\n"
            )
            slow_stub.chmod(slow_stub.stat().st_mode | stat.S_IXUSR)
            t0 = time.monotonic()
            with self.assertRaises(ComputahError) as ctx:
                client = ComputahClient(slow_stub, timeout=0.25, verify_protocol=False)
                client.status()
            elapsed = time.monotonic() - t0
            self.assertEqual(ctx.exception.code, "timeout")
            self.assertLess(elapsed, 2.0, f"timeout took {elapsed:.2f}s (possible close/read hang)")
            if pid_file.exists():
                child_pid = int(pid_file.read_text().strip())
                with self.assertRaises(ProcessLookupError):
                    os.kill(child_pid, 0)

            chatty_stub = Path(td) / "chatty_stub.py"
            chatty_stub.write_text(
                f"#!{sys.executable}\n"
                "import json, sys\n"
                "req = json.loads(sys.stdin.readline())\n"
                "sys.stderr.write('X' * (128 * 1024))\n"
                "sys.stderr.flush()\n"
                "print(json.dumps({'type':'result','request_id':req['request_id'],'ok':True,'result':{'ok':True,'protocol_version':1}}), flush=True)\n"
            )
            chatty_stub.chmod(chatty_stub.stat().st_mode | stat.S_IXUSR)
            with ComputahClient(chatty_stub, timeout=2.0, verify_protocol=False) as chatty:
                res = chatty.status()
                self.assertTrue(res["ok"])


if __name__ == "__main__":
    unittest.main()
