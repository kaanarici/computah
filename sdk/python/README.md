# computah (Python SDK)

Python client for the native `computah` driver, with no dependencies outside the standard library. It keeps one driver process alive across calls.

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

Install locally:

```bash
pip install -e sdk/python
```
