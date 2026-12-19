# computah (Python SDK)

Python client for the native `computah` driver, with no dependencies outside the standard library. It keeps one driver process alive across calls.

Install locally:

```bash
pip install -e sdk/python
```

The SDK looks for a native driver in the checkout's build directories or on `PATH`. If you used the [CLI Quickstart](../../README.md#quickstart), set `COMPUTAH_BIN` to the absolute path shown by `doctor` or pass it to `ComputahClient(binary=...)`. Python does not download the driver or search `~/.computah/runtime` automatically.

The driver enforces the fixed safety block lists; host-app auto-deny, `--app`/`--deny-app` scoping and card scrubbing live in the `computah-driver` MCP server, so scope target apps yourself.

```python
from computah import ComputahClient

with ComputahClient() as driver:
    print(driver.displays())
    apps = driver.apps()
    lease = driver.start(app_id="com.apple.calculator", launch_if_closed=True)
    obs = driver.observe(lease["lease_id"], disable_diffing=True)
    print(obs["tree_markdown"])
    driver.stop(lease["lease_id"])
```
