import { readFileSync, writeFileSync } from 'node:fs';
import { parseSha256Sums, releaseAssetName } from '../../mcp/src/host/auto-install.ts';

const path = new URL('./computah.rb', import.meta.url);
let formula = readFileSync(path, 'utf8');
const version = formula.match(/^  version "([\d.]+)"$/m)?.[1];
if (!version) throw new Error('Missing formula version');
const response = await fetch(`https://github.com/kaanarici/computah/releases/download/v${version}/SHA256SUMS.txt`);
if (!response.ok) throw new Error(`SHA256SUMS.txt: HTTP ${response.status}`);
const sums = parseSha256Sums(await response.text());

for (const os of ['darwin', 'linux']) {
  for (const arch of ['arm64', 'x64']) {
    const asset = releaseAssetName(os, arch);
    const digest = sums.get(asset);
    if (!digest) throw new Error(`Missing checksum for ${asset}`);
    const slot = `${asset}"\n      sha256 "REPLACE_SHA256"`;
    if (!formula.includes(slot)) throw new Error(`Missing placeholder for ${asset}`);
    formula = formula.replace(slot, slot.replace('REPLACE_SHA256', digest));
  }
}
if (formula.includes('REPLACE_SHA256')) throw new Error('Unfilled checksum');
writeFileSync(path, formula);
