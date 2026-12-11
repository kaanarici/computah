#!/usr/bin/env python3
"""report.py RESULTS: each trial of a run.py run as a real grade or infra_error with its cause.

Reads RESULTS/out (copied off the VM): trials/NN-TASK/{command,exit,run.log}, instances.json and objects.tgz
(collect.py). Writes RESULTS/trials/NN-TASK/ (trajectory.json, grade.json, result.json, the grader's stdout and
stderr, instance.json, trial.json) and RESULTS/summary.{json,md}. A trial is graded only when the agent's turn
ended without a harness error and the bench's grader wrote its reward; anything else is infra_error, never a 0.
"""
from __future__ import annotations

import json
import re
import shutil
import sys
import tarfile
from pathlib import Path

KEY = re.compile(r"sk-ant-[A-Za-z0-9_\-]{8,}")
APP = re.compile(r'"id":"([^"]+)","name":"([^"]+)"')


def objects(root: Path):
    """An object URL from the VM as its path under RESULTS/objects, where objects.tgz unpacks."""
    def path(url: str | None) -> Path | None:
        if not url:
            return None
        rel = url.removeprefix("file://").split("/object_store/", 1)
        return root / "object_store" / rel[1] if len(rel) == 2 else None
    return path


def load_state(res: Path) -> list[dict]:
    out, objs = res / "out", res / "objects"
    if (out / "objects.tgz").is_file() and not objs.is_dir():
        with tarfile.open(out / "objects.tgz") as tar:
            tar.extractall(objs, filter="data")
    f = out / "instances.json"
    return json.loads(f.read_text())["instances"] if f.is_file() else []


def stem(task_id: str) -> str:
    return re.sub(r"\(.*\)$", "", task_id).rsplit("/", 1)[-1]


def trajectory_facts(events: list) -> dict:
    result = next((e for e in reversed(events) if isinstance(e, dict) and e.get("type") == "result"), {})
    calls, errors, seen = 0, [], set()
    for e in events:
        if not isinstance(e, dict):
            continue
        for block in ((e.get("message") or {}).get("content") or []) if e.get("type") in ("assistant", "user") else []:
            if not isinstance(block, dict):
                continue
            if block.get("type") == "tool_use":
                calls += 1
            if block.get("type") == "tool_result" and block.get("is_error"):
                content = block.get("content")
                text = " ".join(p.get("text", "") for p in content if isinstance(p, dict)) if isinstance(
                    content, list) else str(content)
                errors.append(text.strip()[:300])
            if block.get("type") == "tool_result":
                seen.update(APP.findall(json.dumps(block.get("content")).replace('\\"', '"')))
    return {"cost_usd": result.get("total_cost_usd"), "num_turns": result.get("num_turns"),
            "result_subtype": result.get("subtype"), "tool_calls": calls, "tool_errors": errors,
            "apps_seen": sorted(seen)}


def classify(trial: Path, inst: dict | None, path) -> dict:
    """The trial's verdict: passed/failed with a grade, or infra_error with its cause."""
    name = trial.name.split("-", 1)[1]
    rc = (trial / "exit").read_text().strip() if (trial / "exit").is_file() else None
    log = (trial / "run.log").read_text(errors="replace")[-20000:] if (trial / "run.log").is_file() else ""
    scope = trial / "allowed_apps.json"
    facts = {"task": name, "agent_env_exit": rc,
             "allowed_apps": json.loads(scope.read_text()) if scope.is_file() else "not recorded"}
    if inst is None:
        cause = "no task instance recorded"
        if rc in ("124", "137", "142"):
            cause = "agent-env timed out before the task ran"
        hint = [line for line in log.splitlines() if re.search(r"error|failed|refused|Traceback", line, re.I)]
        return {**facts, "verdict": "infra_error", "cause": f"{cause}: {hint[-1][:300] if hint else log[-300:]}"}
    md = (inst.get("context") or {}).get("metadata") or {}
    responses = (inst.get("context") or {}).get("prompt_responses") or []
    response = responses[-1] if responses else {}
    verifs = md.get("verifications") or {}
    facts.update(status=inst.get("status"), instance=inst.get("instance_id"), model=response.get("model"),
                 agent_error=response.get("error_message"))
    traj_path = path(response.get("agent_trajectory_object_url"))
    events = []
    if traj_path and traj_path.is_file():
        try:
            events = json.loads(traj_path.read_text())
        except ValueError:
            events = []
        shutil.copy(traj_path, trial / "trajectory.json")
    facts.update(trajectory_facts(events if isinstance(events, list) else []))
    if isinstance(facts["allowed_apps"], list):  # computah lists only in-scope apps, so any other is a scope leak
        allowed = {a.lower() for a in facts["allowed_apps"]}
        facts["apps_outside_scope"] = [f"{i} ({n})" for i, n in facts["apps_seen"]
                                       if i.split("#")[0].lower() not in allowed and n.lower() not in allowed]
    (trial / "grade.json").write_text(json.dumps(verifs, indent=1) + "\n")
    if name == "probe":
        probe = (md.get("grades") or {}).get("probe") or {}
        failed = [r["id"] for r in (verifs.get("probe") or {}).get("results", []) if not r.get("result")]
        ok = probe.get("passed") is True
        return {**facts, "verdict": "passed" if ok else "infra_error",
                "cause": None if ok else f"probe did not pass ({inst.get('status')}): {', '.join(failed)[:400]}"}
    grade = verifs.get("grade") or {}
    extracted = grade.get("extracted_files") or {}
    result = extracted.get("/grade/result.json")
    if result is not None:
        (trial / "result.json").write_text(json.dumps(result, indent=1) + "\n")
    for key in ("stdout", "stderr"):
        if grade.get(key):
            (trial / f"grader.{key}").write_text(str(grade[key]))
    reward = grade.get("score")
    gui = {r.get("id"): r for r in (verifs.get("gui_only") or {}).get("results", [])}
    gui_check = gui.get("gui_only_trajectory") or next(iter(gui.values()), {})
    results = {r.get("id"): r.get("result") for r in (result or {}).get("results", [])} if isinstance(result, dict) else {}
    facts.update(grade=reward, grade_results=results, gui_only_trajectory=gui_check.get("result"))
    harness = facts.get("agent_error") or ""
    if harness and not re.search(r"maximum number of turns|max[_ ]turns", harness, re.I):
        return {**facts, "verdict": "infra_error", "cause": f"agent turn ended in a harness error: {harness[:400]}"}
    if not grade:
        failed = [s["step_id"] for s in inst.get("completed_steps") or [] if s.get("status") != "success"]
        err = str(inst.get("error") or "").strip().splitlines()
        return {**facts, "verdict": "infra_error", "cause": "the grade step never ran" + (
            f"; step {', '.join(failed)} failed: {err[0][:200]} … {err[-1][:200]}" if failed or err else "")}
    if reward is None or result is None:
        why = grade.get("message") or "grader wrote no /grade/result.json or reward.txt"
        err = str(grade.get("stderr") or "").strip().splitlines()
        return {**facts, "verdict": "infra_error",
                "cause": f"no grade: {why}{'; grader stderr: ' + err[-1][:300] if err else ''}"}
    passed = reward == 1.0 and gui_check.get("result") is not False
    return {**facts, "verdict": "passed" if passed else "failed"}


def main() -> int:
    res = Path(sys.argv[1])
    out = res / "out"
    meta = json.loads((res / "meta.json").read_text()) if (res / "meta.json").is_file() else {}
    host = json.loads((out / "host.json").read_text()) if (out / "host.json").is_file() else {}
    instances = load_state(res)
    path = objects(res / "objects")
    by_task: dict[str, list[dict]] = {}
    for inst in sorted(instances, key=lambda d: str(d.get("created_at_utc") or d.get("instance_id"))):
        by_task.setdefault(stem(inst.get("task_id", "")), []).append(inst)
    rows = []
    for trial in sorted((out / "trials").glob("*")) if (out / "trials").is_dir() else []:
        name = trial.name.split("-", 1)[1]
        inst = by_task.get(name, [None]).pop(0) if by_task.get(name) else None
        dest = res / "trials" / trial.name
        dest.mkdir(parents=True, exist_ok=True)
        for f in trial.iterdir():
            shutil.copy(f, dest / f.name)
        if inst is not None:
            (dest / "instance.json").write_text(json.dumps(inst, indent=1) + "\n")
        row = classify(dest, inst, path)
        (dest / "trial.json").write_text(json.dumps(row, indent=1) + "\n")
        rows.append(row)
    for task in meta.get("tasks", []):
        if not any(r["task"] == task for r in rows):
            setup = out / "setup-failed"
            why = meta.get("harness_error") or (setup.read_text().strip() if setup.is_file() else "never started")
            rows.append({"task": task, "verdict": "infra_error", "cause": f"not run: {why}"})
    leaked = [str(p.relative_to(res)) for p in res.rglob("*") if p.is_file() and p.suffix in (".json", ".log", ".txt",
              ".stdout", ".stderr") and KEY.search(p.read_text(errors="ignore"))]
    summary = {"meta": meta, "host": host, "trials": rows, "key_leaks": leaked}
    (res / "summary.json").write_text(json.dumps(summary, indent=1) + "\n")
    lines = [f"# {meta.get('os')} · computah {str(meta.get('commit'))[:12]} · {meta.get('model')}", "",
             f"- Harness: {meta.get('harness')}; bench {meta.get('bench')}; agent-env {meta.get('agentenv')}",
             f"- VM: {json.dumps(meta.get('vm'))}; host {host.get('image')}; computah sha256 {host.get('computah_sha256', '?')[:16]}",
             f"- Started {meta.get('started')}, ended {meta.get('ended')}", "",
             "| # | Task | allowed_apps | Verdict | Grade | gui_only (traj) | Turns | Tool errors | Cost $ | Cause |",
             "|---|---|---|---|---|---|---|---|---|---|"]
    for i, r in enumerate(rows):
        cost = r.get("cost_usd")
        apps = r.get("allowed_apps")
        apps = ", ".join(apps) if isinstance(apps, list) else str(apps or "")
        lines.append(f"| {i} | {r['task']} | {apps} | {r['verdict']} | {r.get('grade', '')} | {r.get('gui_only_trajectory', '')} | "
                     f"{r.get('num_turns', '')} | {len(r.get('tool_errors') or [])} | "
                     f"{'' if cost is None else f'{cost:.4f}'} | {(r.get('cause') or '').replace('|', '/')[:200]} |")
    if leaked:
        lines += ["", f"**Key material found in: {', '.join(leaked)}**"]
    (res / "summary.md").write_text("\n".join(lines) + "\n")
    print("\n".join(lines))
    return 1 if leaked else 0


if __name__ == "__main__":
    sys.exit(main())
