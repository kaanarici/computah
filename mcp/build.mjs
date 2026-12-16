import { execFileSync } from 'node:child_process';
import { chmodSync, copyFileSync, mkdirSync, readFileSync, rmSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { build } from 'esbuild';

const root = dirname(fileURLToPath(import.meta.url));
const tscBin = resolve(root, 'node_modules', '.bin', process.platform === 'win32' ? 'tsc.cmd' : 'tsc');

rmSync(resolve(root, 'dist'), { recursive: true, force: true });
execFileSync(tscBin, ['-p', 'tsconfig.build.json'], { cwd: root, stdio: 'inherit' });

mkdirSync(resolve(root, 'dist/runtime'), { recursive: true });
copyFileSync(resolve(root, 'src/runtime/code-mode-prelude.js'), resolve(root, 'dist/runtime/code-mode-prelude.js'));
mkdirSync(resolve(root, 'dist/features/computer-use/prompts/tools'), { recursive: true });
copyFileSync(
  resolve(root, 'src/features/computer-use/prompts/tools/computer.md'),
  resolve(root, 'dist/features/computer-use/prompts/tools/computer.md'),
);

const replaceExact = (src, from, to, label) => {
  const next = src.replace(from, to);
  if (next === src) throw new Error(`build.mjs: expected pattern not found in ${label}`);
  return next;
};

const inlineAssetsPlugin = {
  name: 'inline-assets',
  setup(b) {
    b.onLoad({ filter: /src[\\/](features[\\/]computer-use[\\/](engine|helper-bundle)|runtime[\\/]code-mode-helpers)\.ts$/ }, (args) => {
      let contents = readFileSync(args.path, 'utf8');
      if (args.path.endsWith('engine.ts')) {
        const md = readFileSync(resolve(root, 'src/features/computer-use/prompts/tools/computer.md'), 'utf8');
        contents = replaceExact(
          contents,
          "readFileSync(new URL('./prompts/tools/computer.md', import.meta.url), 'utf8')",
          JSON.stringify(md),
          'engine.ts',
        );
      } else if (args.path.endsWith('code-mode-helpers.ts')) {
        const js = readFileSync(resolve(root, 'src/runtime/code-mode-prelude.js'), 'utf8');
        contents = replaceExact(
          contents,
          "readFileSync(new URL('./code-mode-prelude.js', import.meta.url), 'utf8')",
          JSON.stringify(js),
          'code-mode-helpers.ts',
        );
      } else if (args.path.endsWith('helper-bundle.ts')) {
        contents = replaceExact(contents, "new URL('../../..', import.meta.url)", "new URL('../..', import.meta.url)", 'helper-bundle.ts');
      }
      return { contents, loader: 'ts' };
    });
  },
};

await build({
  entryPoints: [resolve(root, 'src/host/computer-use-mcp-cli.ts')],
  bundle: true,
  platform: 'node',
  format: 'esm',
  target: 'node22',
  packages: 'bundle',
  minify: true,
  external: ['@earendil-works/pi-codemode', 'quickjs-wasi'],
  outfile: resolve(root, 'dist/host/computer-use-mcp-cli.js'),
  plugins: [inlineAssetsPlugin],
});

if (process.platform !== 'win32') {
  chmodSync(resolve(root, 'dist/host/computer-use-mcp-cli.js'), 0o755);
}
