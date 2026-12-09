import { HostError } from '../contracts/host.ts';
import type { ResearchTask, TaskKind, TaskStatus, Variable } from '../contracts/records.ts';
import type { Sql } from '../contracts/sql.ts';
import { newId } from './ids.ts';

const FINAL: ReadonlySet<TaskStatus> = new Set(['completed', 'failed', 'cancelled']);

type PlanReason =
  | 'unknown-task'
  | 'cycle'
  | 'not-planned'
  | 'blocked'
  | 'another-in-progress'
  | 'not-yours'
  | 'not-in-progress'
  | 'variables-pending'
  | 'unknown-variable'
  | 'reason-required'
  | 'already-filled'
  | 'unknown-capture'
  | 'finished';

export class PlanRefusal extends HostError {
  readonly reason: PlanReason;
  readonly fields: Readonly<Record<string, string>>;
  constructor(reason: PlanReason, fields: Record<string, string>, message: string) {
    super('refused', message);
    this.reason = reason;
    this.fields = fields;
  }
}

const refuse = (reason: PlanReason, fields: Record<string, string>, message: string): never => {
  throw new PlanRefusal(reason, fields, message);
};

type Row = {
  id: string;
  kind: TaskKind;
  title: string;
  objective: string;
  status: TaskStatus;
  assignee: number | null;
  result: string | null;
  notes: string;
  created_at: number;
  updated_at: number;
};

export async function getTask(tx: Sql, id: string): Promise<ResearchTask | undefined> {
  const r = await tx.get<Row>('SELECT * FROM lm_tasks WHERE id = ?', id);
  if (!r) return undefined;
  const deps = await tx.all<{ depends_on: string }>(
    'SELECT depends_on FROM lm_task_deps WHERE task = ? ORDER BY rowid',
    id,
  );
  const variables = await tx.all<Variable>(
    'SELECT name, state, capture, reason FROM lm_task_vars WHERE task = ? ORDER BY rowid',
    id,
  );
  return {
    id: r.id,
    kind: r.kind,
    title: r.title,
    objective: r.objective,
    status: r.status,
    assignee: r.assignee,
    dependsOn: deps.map((d) => d.depends_on),
    variables,
    result: r.result,
    notes: r.notes,
    createdAt: r.created_at,
    updatedAt: r.updated_at,
  };
}

const task = async (tx: Sql, id: string): Promise<ResearchTask> =>
  (await getTask(tx, id)) ?? refuse('unknown-task', { task: id }, `unknown research task ${id}`);

async function checkDependencies(tx: Sql, id: string, dependsOn: string[]): Promise<void> {
  for (const d of dependsOn) {
    await task(tx, d);
    const cycle = await tx.get(
      `WITH RECURSIVE down(id) AS (SELECT ? UNION SELECT t.depends_on FROM lm_task_deps t JOIN down ON t.task = down.id)
       SELECT 1 AS hit FROM down WHERE id = ? LIMIT 1`,
      d,
      id,
    );
    if (cycle) refuse('cycle', { task: id, other: d }, `depending on ${d} would make a cycle`);
  }
}

const setStatus = (tx: Sql, id: string, status: TaskStatus, now: number) =>
  tx.run('UPDATE lm_tasks SET status = ?, updated_at = ? WHERE id = ?', status, now, id);

export async function addTask(
  tx: Sql,
  input: {
    kind: TaskKind;
    title: string;
    objective: string;
    dependsOn: string[];
    variables: string[];
    assignee?: number;
  },
  now: number,
): Promise<ResearchTask> {
  const id = newId('T');
  await checkDependencies(tx, id, input.dependsOn);
  await tx.run(
    "INSERT INTO lm_tasks (id, kind, title, objective, status, assignee, created_at, updated_at) VALUES (?, ?, ?, ?, 'planned', ?, ?, ?)",
    id,
    input.kind,
    input.title,
    input.objective,
    input.assignee ?? null,
    now,
    now,
  );
  for (const d of new Set(input.dependsOn))
    await tx.run('INSERT INTO lm_task_deps (task, depends_on) VALUES (?, ?)', id, d);
  for (const v of new Set(input.variables))
    await tx.run("INSERT INTO lm_task_vars (task, name, state) VALUES (?, ?, 'open')", id, v);
  return task(tx, id);
}

export async function setDependencies(tx: Sql, id: string, dependsOn: string[], now: number): Promise<void> {
  await task(tx, id);
  await checkDependencies(tx, id, dependsOn);
  await tx.run('DELETE FROM lm_task_deps WHERE task = ?', id);
  for (const d of new Set(dependsOn)) await tx.run('INSERT INTO lm_task_deps (task, depends_on) VALUES (?, ?)', id, d);
  await tx.run('UPDATE lm_tasks SET updated_at = ? WHERE id = ?', now, id);
}

export async function reviseTask(
  tx: Sql,
  id: string,
  change: { title?: string; objective?: string; dependsOn?: string[] },
  now: number,
): Promise<ResearchTask> {
  const t = await task(tx, id);
  if (t.status !== 'planned')
    refuse(
      'not-planned',
      { task: id, status: t.status },
      `research task ${id} is ${t.status}; only planned tasks can be revised`,
    );
  if (change.dependsOn) await setDependencies(tx, id, change.dependsOn, now);
  await tx.run(
    'UPDATE lm_tasks SET title = ?, objective = ?, updated_at = ? WHERE id = ?',
    change.title ?? t.title,
    change.objective ?? t.objective,
    now,
    id,
  );
  return task(tx, id);
}

const unfinishedDependencies = async (tx: Sql, id: string): Promise<string[]> =>
  (
    await tx.all<{ id: string }>(
      `SELECT t.id FROM lm_task_deps d JOIN lm_tasks t ON t.id = d.depends_on
       WHERE d.task = ? AND t.status NOT IN ('completed', 'failed', 'cancelled') ORDER BY d.rowid`,
      id,
    )
  ).map((r) => r.id);

export async function readiness(tx: Sql, id: string): Promise<TaskStatus | 'ready' | 'blocked'> {
  const t = await task(tx, id);
  if (t.status !== 'planned') return t.status;
  return (await unfinishedDependencies(tx, id)).length ? 'blocked' : 'ready';
}

export async function inProgressFor(tx: Sql, assignee: number): Promise<string | undefined> {
  return (
    await tx.get<{ id: string }>("SELECT id FROM lm_tasks WHERE assignee = ? AND status = 'in_progress'", assignee)
  )?.id;
}

// A task this assignee holds, or an unassigned or own planned task whose dependencies are all finished.
export async function workFor(tx: Sql, assignee: number): Promise<boolean> {
  return Boolean(
    await tx.get(
      `SELECT 1 FROM lm_tasks t WHERE (assignee = ? OR assignee IS NULL) AND (status = 'in_progress' OR
       (status = 'planned' AND NOT EXISTS (SELECT 1 FROM lm_task_deps d JOIN lm_tasks u ON u.id = d.depends_on
        WHERE d.task = t.id AND u.status NOT IN ('completed', 'failed', 'cancelled')))) LIMIT 1`,
      assignee,
    ),
  );
}

export const openVariables = (t: ResearchTask): string[] =>
  t.variables.filter((v) => v.state === 'open').map((v) => v.name);

export async function startTask(tx: Sql, id: string, assignee: number, now: number): Promise<ResearchTask> {
  const t = await task(tx, id);
  if (t.status !== 'planned' && t.status !== 'paused')
    refuse('not-planned', { task: id, status: t.status }, `research task ${id} is ${t.status}`);
  if (t.assignee !== null && t.assignee !== assignee)
    refuse('not-yours', { task: id }, `research task ${id} is assigned to another agent`);
  const pending = await unfinishedDependencies(tx, id);
  if (pending.length) {
    const fields = { task: id, pending: pending.join(', '), is_are: pending.length === 1 ? 'is' : 'are' };
    refuse('blocked', fields, `research task ${id} waits for ${pending.join(', ')}`);
  }
  const busy = await inProgressFor(tx, assignee);
  if (busy) refuse('another-in-progress', { task: id, current: busy }, `this agent is already working on ${busy}`);
  await tx.run(
    "UPDATE lm_tasks SET status = 'in_progress', assignee = ?, updated_at = ? WHERE id = ?",
    assignee,
    now,
    id,
  );
  return task(tx, id);
}

async function finish(
  tx: Sql,
  id: string,
  status: TaskStatus,
  result: string | null,
  now: number,
): Promise<ResearchTask> {
  const t = await task(tx, id);
  if (FINAL.has(t.status))
    refuse('finished', { task: id, status: t.status }, `research task ${id} is already ${t.status}`);
  await tx.run('UPDATE lm_tasks SET status = ?, result = ?, updated_at = ? WHERE id = ?', status, result, now, id);
  return task(tx, id);
}

function inProgress(t: ResearchTask, by?: number): void {
  if (t.status !== 'in_progress' || (by !== undefined && t.assignee !== by))
    refuse(
      'not-in-progress',
      { task: t.id, status: t.status },
      `research task ${t.id} is ${t.status}, not in progress`,
    );
}

export async function completeTask(
  tx: Sql,
  id: string,
  result: string,
  now: number,
  by?: number,
): Promise<ResearchTask> {
  const t = await task(tx, id);
  inProgress(t, by);
  const open = openVariables(t);
  if (open.length)
    refuse(
      'variables-pending',
      { task: id, names: open.join(', ') },
      `required variables not captured or skipped: ${open.join(', ')}`,
    );
  return finish(tx, id, 'completed', result, now);
}

export async function failTask(tx: Sql, id: string, reason: string, now: number, by?: number): Promise<ResearchTask> {
  if (by !== undefined) inProgress(await task(tx, id), by);
  return finish(tx, id, 'failed', reason, now);
}
export const cancelTask = (tx: Sql, id: string, now: number) => finish(tx, id, 'cancelled', null, now);

export async function pauseTask(tx: Sql, id: string, now: number): Promise<void> {
  const t = await task(tx, id);
  if (t.status !== 'in_progress' && t.status !== 'planned')
    refuse('not-planned', { task: id, status: t.status }, `research task ${id} is ${t.status}`);
  await setStatus(tx, id, 'paused', now);
}

function variable(t: ResearchTask, name: string): Variable {
  return (
    t.variables.find((v) => v.name === name) ??
    refuse('unknown-variable', { task: t.id, name }, `${name} is not a required variable of ${t.id}`)
  );
}

export async function fillVariable(tx: Sql, id: string, name: string, capture: string, now: number): Promise<void> {
  const t = await task(tx, id);
  inProgress(t);
  variable(t, name);
  if (!(await tx.get('SELECT 1 AS hit FROM lm_captures WHERE id = ?', capture)))
    refuse('unknown-capture', { capture }, `unknown capture ${capture}`);
  await tx.run(
    "UPDATE lm_task_vars SET state = 'filled', capture = ?, reason = NULL WHERE task = ? AND name = ?",
    capture,
    id,
    name,
  );
  await tx.run('UPDATE lm_tasks SET updated_at = ? WHERE id = ?', now, id);
}

export async function skipVariable(
  tx: Sql,
  id: string,
  name: string,
  reason: string,
  now: number,
  by?: number,
): Promise<void> {
  const t = await task(tx, id);
  if (FINAL.has(t.status))
    refuse('finished', { task: id, status: t.status }, `research task ${id} is already ${t.status}`);
  if (by !== undefined && t.assignee !== null && t.assignee !== by)
    refuse('not-yours', { task: id }, `research task ${id} is assigned to another agent`);
  if (!reason.trim()) refuse('reason-required', { task: id, name }, 'a skip needs a reason');
  const v = variable(t, name);
  if (v.state === 'filled') refuse('already-filled', { name, capture: v.capture ?? '' }, `${name} is already captured`);
  await tx.run(
    "UPDATE lm_task_vars SET state = 'skipped', reason = ? WHERE task = ? AND name = ?",
    reason.trim(),
    id,
    name,
  );
  await tx.run('UPDATE lm_tasks SET updated_at = ? WHERE id = ?', now, id);
}
