// A one-package npm registry, so a test machine installs the candidate tarball through the same `npx computah-driver`
// a stranger types, without publishing it. Serves the packument and bytes of one .tgz; every other request is
// redirected to registry.npmjs.org. Usage: node registry.mjs <package.tgz> [port]   (default port 4873)
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { basename } from 'node:path';

const [tgz, port = '4873'] = process.argv.slice(2);
const bytes = readFileSync(tgz);
const pkg = JSON.parse(execFileSync('tar', ['-xzOf', tgz, 'package/package.json'], { encoding: 'utf8' }));
const file = basename(tgz);
const base = `http://127.0.0.1:${port}`;
const packument = JSON.stringify({
  name: pkg.name,
  'dist-tags': { latest: pkg.version },
  versions: {
    [pkg.version]: {
      ...pkg,
      _id: `${pkg.name}@${pkg.version}`,
      dist: {
        tarball: `${base}/${pkg.name}/-/${file}`,
        shasum: createHash('sha1').update(bytes).digest('hex'),
        integrity: `sha512-${createHash('sha512').update(bytes).digest('base64')}`,
      },
    },
  },
});
createServer((req, res) => {
  const path = decodeURIComponent(req.url.split('?')[0]);
  if (path === `/${pkg.name}`) return res.writeHead(200, { 'content-type': 'application/json' }).end(packument);
  if (path === `/${pkg.name}/-/${file}`) return res.writeHead(200, { 'content-type': 'application/octet-stream' }).end(bytes);
  res.writeHead(req.method === 'GET' ? 302 : 307, { location: `https://registry.npmjs.org${req.url}` }).end();
}).listen(Number(port), '127.0.0.1', () => console.log(`registry: ${pkg.name}@${pkg.version} on ${base}`));
