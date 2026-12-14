import { test } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { safetyTableProblems } from './repro.mjs';

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const files = execFileSync('git', [
  'grep', '-l', '-E', 'const (BLOCKED_|SENSITIVE_FIELD|LOCKER_PROC|SCREENSAVER_SERV)|fn screen_lock_evaluation', '--', 'crates',
], { cwd: ROOT, encoding: 'utf8' }).trim().split('\n').map(file => [file, readFileSync(join(ROOT, file), 'utf8')]);

test('all required safety tables must be present and nonempty', () => {
  assert.deepEqual(safetyTableProblems(files, files), []);
  const renamed = files.map(([file, src]) => [file, src.replace('const BLOCKED_MENU_PREFIXES:', 'const MENU_PREFIXES:')]);
  assert.ok(safetyTableProblems(renamed, renamed).some(problem => problem.includes('BLOCKED_MENU_PREFIXES')));
});

test('a safety table can grow, but entries cannot disappear or move to a different file', () => {
  const table = (file, entries) => [file, `const BLOCKED_BG_MENU_PREFIXES: &[&str] = &${JSON.stringify(entries)};`];
  const before = [...files, table('a.rs', ['alpha', 'beta'])];
  const removed = [...files, table('a.rs', ['alpha'])];
  assert.deepEqual(safetyTableProblems(before, [...files, table('a.rs', ['alpha', 'beta', 'gamma'])]), []);
  for (const after of [removed, [...removed, table('b.rs', ['beta'])]]) {
    assert.ok(safetyTableProblems(before, after).some(problem => problem.includes('a.rs') && problem.includes('beta')));
  }
});
