import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { strict as assert } from 'node:assert';

const base = new URL('../apps/desktop/src-tauri/', import.meta.url);
const config = JSON.parse(readFileSync(new URL('tauri.windows.conf.json', base), 'utf8'));
const hashes = {
  'pdfium.dll': '11d98455fb929224ae006ee7ff4166acd8e251a76bd258938e8baf8a4458d710',
  'pdfium-licenses.zip': '23e049d192024521be0792bd795430ce66d1d6b9d86290c73378e357a300d272',
};

for (const [name, hash] of Object.entries(hashes)) {
  const resource = `resources/windows/${name}`;
  assert.equal(config.bundle.resources[resource], name, `Missing bundle mapping for ${name}`);
  const bytes = readFileSync(new URL(resource, base));
  assert.equal(createHash('sha256').update(bytes).digest('hex'), hash, `Unexpected ${name}`);
}
