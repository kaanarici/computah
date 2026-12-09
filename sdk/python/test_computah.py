import os
import stat
import sys
import tempfile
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
            slow_stub.write_text(
                f"#!{sys.executable}\n"
                "import sys, time\n"
                "sys.stdin.readline()\n"
                "time.sleep(5)\n"
            )
            slow_stub.chmod(slow_stub.stat().st_mode | stat.S_IXUSR)
            with self.assertRaises(ComputahError) as ctx:
                client = ComputahClient(slow_stub, timeout=0.25, verify_protocol=False)
                client.status()
            self.assertEqual(ctx.exception.code, "timeout")


if __name__ == "__main__":
    unittest.main()
