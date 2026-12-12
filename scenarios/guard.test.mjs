import { test } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { safetyEntries, safetyTableProblems } from './repro.mjs';

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const files = execFileSync('git', ['grep', '-l', '-E', 'const (BLOCKED_|SENSITIVE_FIELD|LOCKER_PROC|SCREENSAVER_SERV)|fn screen_lock_evaluation', '--', 'crates'], { cwd: ROOT, encoding: 'utf8' })
  .split('\n')
  .filter(Boolean)
  .map((f) => [f, readFileSync(join(ROOT, f), 'utf8')]);
const POLICY = 'crates/computah/src/policy.rs';
const edit = (from, to) => files.map(([f, s]) => [f, f === POLICY ? s.replace(from, to) : s]);

test('every safety table is found, with entries, and the tree passes against itself', () => {
  assert.deepEqual(safetyTableProblems(files, files), []);
  assert.deepEqual([...safetyEntries(files)[`${POLICY}: BLOCKED_BG_MENU_PREFIXES`]], ['"copy "', '"cut "', '"paste "']);
});

test('deleting "cut " from the one-line BLOCKED_BG_MENU_PREFIXES fails the guard', () => {
  const now = edit('&["copy ", "cut ", "paste "]', '&["copy ", "paste "]');
  assert.notDeepEqual(now, files);
  assert.deepEqual(safetyTableProblems(files, now), [`safety table ${POLICY}: BLOCKED_BG_MENU_PREFIXES: "cut " removed; safety tables are append-only`]);
});

test('a listed table that is renamed away is an error, not a silent skip', () => {
  const problems = safetyTableProblems(files, edit('const BLOCKED_MENU_PREFIXES:', 'const MENU_PREFIXES:'));
  assert.ok(problems.includes('safety table BLOCKED_MENU_PREFIXES: not found; the guard cannot check it'), problems.join('\n'));
});

test('a table is scoped to its file: moving an entry to the same-named table elsewhere still fails', () => {
  const now = edit('"cut ", ', '').concat([['crates/other.rs', 'const BLOCKED_BG_MENU_PREFIXES: &[&str] = &["cut "];']]);
  assert.ok(safetyTableProblems(files, now).some((p) => p.includes(`${POLICY}: BLOCKED_BG_MENU_PREFIXES: "cut " removed`)));
});
