#!/usr/bin/env python3
"""collect.py OUT [--mark]: this run's task instances out of agent-env's local store, with every object they name.

--mark records the instances already in the store (a VM from a snapshot holds earlier runs'). Without it, writes
OUT/instances.json (each new instance, and each artifact document it names) and OUT/objects.tgz (each file under the
object store those documents name: trajectories, grader outputs, snapshots, recordings).
"""
import json
import os
import re
import sqlite3
import sys
import tarfile
from pathlib import Path

STATE = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state") / "agent-env"
URL = re.compile(r"(?:file://)?(/[^\"'\s]*/object_store/[^\"'\s]+)")


def rows(table: str):
    for db in sorted((STATE / "document_store").glob("*.db")):
        con = sqlite3.connect(db)
        if con.execute("select 1 from sqlite_master where name=?", (table,)).fetchone():
            yield from (json.loads(doc) for (doc,) in con.execute(f"select doc from {table}"))


def main() -> None:
    out = Path(sys.argv[1])
    mark = out / "instances-before.json"
    if "--mark" in sys.argv:
        mark.write_text(json.dumps(sorted({i["instance_id"] for i in rows("docs_task_instances")})))
        return
    before = set(json.loads(mark.read_text())) if mark.is_file() else set()
    instances = [i for i in rows("docs_task_instances") if i["instance_id"] not in before]
    text = json.dumps(instances)
    snapshots = [s["id"] for i in instances for s in ((i.get("context") or {}).get("metadata") or {}).get(
        "env_snapshotted_universes", {}).values() if isinstance(s, dict) and s.get("id")]
    artifacts = [a for a in rows("docs_artifacts")
                 if any(str(a.get("id", "")).startswith(s + "-") for s in snapshots)]
    (out / "instances.json").write_text(json.dumps({"instances": instances, "artifacts": artifacts}, indent=1))
    paths = {Path(p) for p in URL.findall(text + json.dumps(artifacts))}
    with tarfile.open(out / "objects.tgz", "w:gz") as tar:
        for p in sorted(paths):
            if p.exists() and STATE in p.parents:
                tar.add(p, arcname=str(p.relative_to(STATE)))


if __name__ == "__main__":
    main()
