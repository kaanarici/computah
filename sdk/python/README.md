# computah (Python SDK)

Zero-dependency Python client for the native `computah` NDJSON stdio driver. Keeps one persistent helper process alive across calls instead of spawning subprocesses per request.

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
