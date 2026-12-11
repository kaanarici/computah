"""Computah as a Scale AgentEnv computer driver on macOS, Linux (X11/AT-SPI2), and Windows 11.

Spawns Computah's standalone computer-use MCP server (`service/src/host/computer-use-mcp-cli.ts`), which reuses
`service/src/domain/agent-mcp.ts` and `service/src/features/computer-use/feature.ts`, exposing ONLY:
- `repl`: Computah's sandboxed QuickJS VM whose sole API is the frozen `computer` global (no fs, network, shell, or browser).

Each agent session gets its own stdio MCP server with `--app` for every app named in `driver_settings.allowed_apps`,
else in `allowed_apps.json` beside this file (bench/run stages it per trial), else unrestricted non-blocked apps; closed
on idle/LRU eviction.
"""
from __future__ import annotations

import asyncio
import contextlib
import functools
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from datetime import timedelta
from pathlib import Path
from typing import Any, AsyncIterator, Callable, NamedTuple, TextIO

HERE = Path(__file__).resolve().parent
MANIFEST = HERE / "mcp.json"
STAGED_SCOPE = HERE / "allowed_apps.json"


class _OS(NamedTuple):
    driver: str
    prefix: Path
    helper: str
    kept: tuple[str, ...]
    path: str


OSES = {
    "macos": _OS(
        "MacOSDriver",
        Path("/opt/agentenv/computah"),
        "computah",
        (),
        "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
    ),
    "linux": _OS(
        "X11Driver",
        Path("/opt/agentenv/computah"),
        "computah",
        ("DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR", "AT_SPI_BUS_ADDRESS", "XDG_SESSION_TYPE"),
        "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
    ),
    "windows": _OS(
        "WindowsDriver",
        Path(r"C:\opt\agentenv\computah"),
        "computah.exe",
        (
            "USERNAME",
            "USERDOMAIN",
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
            "APPDATA",
            "LOCALAPPDATA",
            "TEMP",
            "TMP",
            "SystemRoot",
            "SystemDrive",
            "windir",
            "ComSpec",
            "PATHEXT",
            "ProgramData",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "CommonProgramFiles",
            "PUBLIC",
            "ALLUSERSPROFILE",
            "COMPUTERNAME",
        ),
        r"{SystemRoot}\System32;{SystemRoot};{SystemRoot}\System32\Wbem",
    ),
}
OS_NAME = {"darwin": "macos", "win32": "windows"}.get(sys.platform, "linux")
OS = OSES[OS_NAME]

ANNOTATIONS = {
    "repl": {"readOnlyHint": False, "destructiveHint": True, "openWorldHint": True},
}
IDLE_S, MAX_SESSIONS, SWEEP_S = 1800, 8, 60
CLOSE_TIMEOUT_S = 10
SELF_TEST_TIMEOUT_S = 15
MCP_READY_TIMEOUT_S = 30
MCP_CALL_TIMEOUT_S = 330  # QuickJS allows 300 seconds per run.
MCP_STDERR_BYTES = 4096
KEPT = ("HOME", "USER", "LOGNAME", "TMPDIR", "LANG")


def resolve_prefix() -> Path:
    env_prefix = os.environ.get("COMPUTAH_AGENTENV_PREFIX")
    return Path(env_prefix) if env_prefix else OS.prefix


def resolve_node(prefix: Path | None = None) -> str:
    env_node = os.environ.get("COMPUTAH_NODE_BIN")
    if env_node:
        return env_node
    base = prefix or resolve_prefix()
    bundled = base / "node" / ("node.exe" if OS_NAME == "windows" else "bin/node")
    if bundled.is_file():
        return str(bundled)
    return shutil.which("node") or "node"


def resolve_cli(prefix: Path | None = None) -> Path:
    env_cli = os.environ.get("COMPUTAH_MCP_CLI")
    if env_cli:
        return Path(env_cli)
    base = prefix or resolve_prefix()
    staged = base / "service" / "src" / "host" / "computer-use-mcp-cli.ts"
    if staged.is_file():
        return staged
    repo_fallback = HERE.parents[2] / "service" / "src" / "host" / "computer-use-mcp-cli.ts"
    return repo_fallback if repo_fallback.is_file() else staged


def resolve_helper(prefix: Path | None = None) -> Path:
    env_bin = os.environ.get("COMPUTAH_BIN")
    if env_bin:
        return Path(env_bin)
    base = prefix or resolve_prefix()
    if OS_NAME == "macos":
        bundled = base / "Computah.app" / "Contents" / "MacOS" / OS.helper
        if bundled.is_file():
            return bundled
    return base / "bin" / OS.helper


def staged_scope(path: Path = STAGED_SCOPE) -> list[str] | None:
    return json.loads(path.read_text(encoding="utf-8")) if path.is_file() else None


def build_cli_args(
    cli_path: Path,
    helper_path: Path,
    allowed_apps: list[str] | None,
) -> list[str]:
    """Arguments for `node mcp-cli.ts --transport stdio --helper <path> [--app <name>]...`."""
    args = [str(cli_path), "--transport", "stdio", "--helper", str(helper_path)]
    for app in allowed_apps or []:
        args.extend(["--app", app])
    return args


def build_env(os_name: str = OS_NAME, source: dict[str, str] | None = None) -> dict[str, str]:
    """Minimal clean environment for the Computah MCP subprocess (no deploy secrets, silent notifications)."""
    spec = OSES[os_name]
    env_in = os.environ if source is None else source
    out = {k: env_in[k] for k in (*KEPT, *spec.kept) if k in env_in}
    system_root = env_in.get("SystemRoot", r"C:\Windows")
    path = spec.path.format(SystemRoot=system_root)
    bundled_node_bin = resolve_prefix() / "node" / "bin"
    if os_name != "windows" and bundled_node_bin.is_dir():
        path = f"{bundled_node_bin}:{path}"
    out["PATH"] = path
    out["COMPUTAH_NOTIFY_SILENT"] = "1"
    out["COMPUTAH_SECRETS"] = "memory"
    return out


@functools.cache
def load_manifest(path: Path = MANIFEST) -> dict[str, Any]:
    return json.loads(path.read_text(encoding="utf-8"))


def diff_manifest(
    instructions: str | None,
    listed_tools: dict[str, dict[str, Any]],
    manifest: dict[str, Any],
) -> list[str]:
    """Returns names of any manifest mismatches (`instructions` or tool names)."""
    changed: list[str] = []
    if instructions != manifest.get("instructions"):
        changed.append("instructions")
    pinned = {tool["name"]: tool for tool in manifest.get("tools", [])}
    for name in sorted(listed_tools.keys() | pinned.keys()):
        if name not in listed_tools or name not in pinned:
            changed.append(name)
            continue
        if any(listed_tools[name].get(key) != val for key, val in pinned[name].items()):
            changed.append(name)
    return changed


def probe_helper_self_test(helper_path: Path) -> tuple[bool, str]:
    """Runs `computah --self-test` and checks that it exits 0 with `ok: true`."""
    if not helper_path.is_file():
        return False, f"helper binary not found at {helper_path}"
    try:
        proc = subprocess.run(
            [str(helper_path), "--self-test"],
            capture_output=True,
            text=True,
            timeout=SELF_TEST_TIMEOUT_S,
            check=False,
        )
    except Exception as exc:
        return False, f"self-test failed to execute: {type(exc).__name__}: {exc}"
    if proc.returncode != 0:
        return False, f"self-test exited {proc.returncode}: {(proc.stderr or proc.stdout).strip()[:200]}"
    try:
        payload = json.loads(proc.stdout)
    except ValueError as exc:
        return False, f"self-test output was not valid JSON: {exc}"
    if payload.get("ok") is not True:
        return False, f"self-test reported ok={payload.get('ok')!r}"
    return True, f"helper ready ({payload.get('platform', OS_NAME)})"


@contextlib.contextmanager
def _record_mcp_stderr() -> Any:
    # stdio_client gives the child a real fd, so no asyncio reader can fall behind or fill a pipe.
    with tempfile.TemporaryFile(mode="w+", encoding="utf-8") as errlog:
        try:
            yield errlog
        except Exception as exc:
            size = errlog.buffer.seek(0, os.SEEK_END)
            errlog.buffer.seek(max(0, size - MCP_STDERR_BYTES))
            tail = errlog.buffer.read(MCP_STDERR_BYTES).decode("utf-8", errors="replace").strip()
            if tail:
                raise ConnectionError(
                    f"{type(exc).__name__}: {exc}\nMCP stderr (last {MCP_STDERR_BYTES} bytes):\n{tail}"
                ) from exc
            raise


def _settle(answer: asyncio.Future[Any], *, result: Any = None, error: BaseException | None = None) -> None:
    if answer.done():
        return
    if error is not None:
        answer.set_exception(error)
    else:
        answer.set_result(result)


class _Session:
    """One caller's stdio MCP subprocess, serialized through a single task queue with clean restart on exit."""

    def __init__(self, open_server: Callable[[], contextlib.AbstractAsyncContextManager[tuple[Any, Any]]]) -> None:
        self._open = open_server
        self._calls: asyncio.Queue[tuple[str, dict[str, Any], asyncio.Future[Any]] | None] | None = None
        self._serving: set[asyncio.Task[None]] = set()
        self.used, self.busy = time.monotonic(), 0

    async def call(self, tool: str, arguments: dict[str, Any]) -> Any:
        if self._calls is None:
            self._calls = asyncio.Queue()
            serving = asyncio.create_task(self._serve(self._calls))
            self._serving.add(serving)
            serving.add_done_callback(self._serving.discard)
        answer: asyncio.Future[Any] = asyncio.get_running_loop().create_future()
        self.busy += 1
        try:
            self._calls.put_nowait((tool, arguments, answer))
            return await answer
        finally:
            self.busy -= 1
            self.used = time.monotonic()

    async def close(self) -> None:
        if self._calls is not None:
            self._calls.put_nowait(None)
            self._calls = None
        if serving := set(self._serving):
            _, late = await asyncio.wait(serving, timeout=CLOSE_TIMEOUT_S)
            for task in late:
                task.cancel()

    async def _serve(self, calls: asyncio.Queue[tuple[str, dict[str, Any], asyncio.Future[Any]] | None]) -> None:
        stopped: BaseException = ConnectionError("computah mcp stopped")
        answer: asyncio.Future[Any] | None = None
        try:
            async with self._open() as (session, _):
                try:
                    while (item := await calls.get()) is not None:
                        tool, arguments, answer = item
                        if not answer.done():
                            result = await session.call_tool(tool, arguments)
                            _settle(answer, result=result)
                        answer = None
                finally:
                    self._let_go(calls)
        except Exception as exc:
            stopped = exc
        finally:
            self._let_go(calls)
            if answer is not None:
                _settle(answer, error=stopped)
            while not calls.empty():
                if (item := calls.get_nowait()) is not None:
                    _settle(item[-1], error=stopped)

    def _let_go(self, calls: asyncio.Queue[Any]) -> None:
        if self._calls is calls:
            self._calls = None


def supported_targets() -> list[dict[str, Any]]:
    targets = [
        {"os": {"type": "macos", "display": ["aqua"]}, "arch": ["arm64"]},
        {"os": {"type": "linux", "display": ["x11"]}, "arch": ["amd64", "arm64"]},
        {"os": {"type": "windows", "display": ["dwm"]}, "arch": ["amd64"]},
    ]
    staged = HERE / "payload-target.json"
    if not staged.is_file():
        return targets
    os_name, arch = json.loads(staged.read_text(encoding="utf-8"))
    for target in targets:
        if target["os"]["type"] == os_name and arch in target["arch"]:
            return [{**target, "arch": [arch]}]
    raise ValueError(f"Unsupported staged Computah target: {os_name}/{arch}")


try:
    from mcp import ClientSession, StdioServerParameters
    from mcp.client.stdio import stdio_client
    from mcp.types import CallToolResult, InitializeResult, TextContent
    from pydantic import Field

    from agentenv_protocol import ForwardedTool, ToolContext, computer, server_instructions
    from agentenv_protocol.computer import ComputerSettings, ReadyCheck, computer_driver

    OSDriver = getattr(computer, OS.driver)

    @computer_driver(
        name="computah",
        supports=supported_targets(),
    )
    class ComputahDriver(OSDriver):
        class Settings(ComputerSettings):
            #: Apps the agent may observe and act on, by name or bundle/exe identifier (None = all non-blocked apps).
            allowed_apps: list[str] | None = Field(default=None, min_length=1)

        def __init__(self) -> None:
            super().__init__()
            self._pinned: list[ReadyCheck] | None = None
            self._sessions: dict[str | None, _Session] = {}
            self._sweeper: asyncio.Task[None] | None = None
            self._closing: set[asyncio.Task[None]] = set()

        def forwarded_tools(self) -> list[ForwardedTool]:
            return [
                ForwardedTool.listed(
                    {**tool, "annotations": {**(tool.get("annotations") or {}), **ANNOTATIONS.get(tool["name"], {})}},
                    functools.partial(self._forward, tool["name"]),
                )
                for tool in load_manifest()["tools"]
            ]

        @server_instructions
        def computah_instructions(self) -> str:
            return load_manifest()["instructions"]

        async def ready_checks(self) -> list[ReadyCheck]:
            if self._pinned is None or not all(check.ok for check in self._pinned):
                self._pinned = await self._pinned_checks()
            return [*self._pinned, *await super().ready_checks()]

        async def _forward(self, tool: str, /, **arguments: Any) -> CallToolResult:
            caller = ToolContext.current().caller.session
            sess = self._sessions.pop(caller, None) or _Session(self._server)
            self._evict(keep=MAX_SESSIONS - 1)
            self._sessions[caller] = sess
            if self._sweeper is None or self._sweeper.done():
                self._sweeper = asyncio.create_task(self._sweep())
            try:
                return await sess.call(tool, arguments)
            except Exception as exc:
                return CallToolResult(
                    isError=True,
                    content=[
                        TextContent(
                            type="text",
                            text=f"Computah MCP failed before answering, so {tool} may have run: {type(exc).__name__}: {exc}",
                        )
                    ],
                )

        def _evict(self, keep: int = MAX_SESSIONS) -> None:
            now = time.monotonic()
            free = [caller for caller, sess in self._sessions.items() if not sess.busy]
            idle = [caller for caller in free if now - self._sessions[caller].used > IDLE_S]
            over = max(0, len(self._sessions) - len(idle) - keep)
            spare = [caller for caller in free if caller not in idle][:over]
            for caller in [*idle, *spare]:
                closing = asyncio.create_task(self._sessions.pop(caller).close())
                self._closing.add(closing)
                closing.add_done_callback(self._closing.discard)

        async def _sweep(self) -> None:
            while self._sessions:
                await asyncio.sleep(SWEEP_S)
                self._evict()

        @contextlib.asynccontextmanager
        async def _server(self) -> AsyncIterator[tuple[ClientSession, InitializeResult]]:
            params = StdioServerParameters(
                command=resolve_node(),
                args=build_cli_args(resolve_cli(), resolve_helper(), self.settings.allowed_apps or staged_scope()),
                env=build_env(),
            )
            with _record_mcp_stderr() as errlog:
                async with (
                    stdio_client(params, errlog=errlog) as (read, write),
                    ClientSession(read, write, read_timeout_seconds=timedelta(seconds=MCP_CALL_TIMEOUT_S)) as session,
                ):
                    async with asyncio.timeout(MCP_READY_TIMEOUT_S):
                        initialized = await session.initialize()
                    yield session, initialized

        async def _pinned_checks(self) -> list[ReadyCheck]:
            helper_ok, helper_msg = await asyncio.to_thread(probe_helper_self_test, resolve_helper())
            checks = [ReadyCheck("Computah helper", helper_ok, helper_msg)]
            if not helper_ok:
                return checks
            try:
                async with self._server() as (session, initialized):
                    async with asyncio.timeout(MCP_READY_TIMEOUT_S):
                        listed = (await session.list_tools()).tools
                        probed = await session.call_tool("repl", {"code": "return await computer.listApps();"})
            except Exception as exc:
                return [*checks, ReadyCheck("Computah MCP", False, f"mcp-cli did not answer: {type(exc).__name__}: {exc}")]
            running = {t.name: t.model_dump(mode="json", exclude_none=True) for t in listed}
            changed = diff_manifest(initialized.instructions, running, load_manifest())
            answer = " ".join(c.text for c in probed.content if isinstance(c, TextContent)).strip()
            apps_ok = not probed.isError and bool(answer)
            return [
                *checks,
                ReadyCheck(
                    "Computah tools",
                    not changed,
                    f"instructions and {len(running)} tools match {MANIFEST.name}"
                    if not changed
                    else f"manifest mismatch: {', '.join(changed)}",
                ),
                ReadyCheck(
                    "Computah answers",
                    apps_ok,
                    f"listed apps ({len(answer.splitlines())} lines)" if apps_ok else f"apps probe failed: {answer[:160]}",
                ),
            ]
except ImportError:
    ComputahDriver = None  # Offline unit-test mode when agentenv_protocol is not installed.
