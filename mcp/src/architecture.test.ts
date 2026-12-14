import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import { dirname, posix, sep } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import ts from 'typescript';

test('production modules form an acyclic graph with host wiring at the edge', () => {
  const root = dirname(fileURLToPath(import.meta.url));
  const modules = new Set(readdirSync(root, { recursive: true, encoding: 'utf8' })
    .filter(path => /\.[jt]s$/.test(path) && !path.endsWith('.test.ts'))
    .map(path => path.split(sep).join('/')));
  const visited = new Set<string>();
  const visit = (path: string, parents: string[]) => {
    assert.ok(!parents.includes(path), [...parents, path].join(' -> '));
    if (visited.has(path)) return;
    visited.add(path);
    const source = readFileSync(new URL(path, import.meta.url), 'utf8');
    for (const { fileName } of ts.preProcessFile(source, true, true).importedFiles) {
      if (!fileName.startsWith('.')) continue;
      const target = posix.join(posix.dirname(path), fileName);
      assert.ok(modules.has(target), `${path} imports unknown production module ${target}`);
      if (!path.startsWith('host/') && path !== 'index.ts') {
        assert.ok(!target.startsWith('host/') && target !== 'index.ts', `${path} imports ${target}`);
      }
      visit(target, [...parents, path]);
    }
  };
  for (const path of modules) visit(path, []);
});
