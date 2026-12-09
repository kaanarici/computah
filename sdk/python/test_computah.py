import unittest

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


if __name__ == "__main__":
    unittest.main()
