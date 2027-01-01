// One plate per process. The bundled engine host speaks the same protocol as the browser worker.
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { Worker } from 'node:worker_threads';

const root = process.argv[2];
const json = path => JSON.parse(readFileSync(path, 'utf8'));
const base = join(root, json(join(root, 'version.json')).tag);
const host = json(join(base, 'manifest.json')).host.file;
const input = json(0);
for (const obj of input.objects) obj.mesh.positions = new Float32Array(obj.mesh.positions);
const worker = new Worker(join(base, host));
let id = 0;
function request(op, params) {
  return new Promise((resolve, reject) => {
    const receive = m => {
      if (m.id !== id || !['result', 'error'].includes(m.kind)) return;
      worker.off('message', receive);
      if (m.kind === 'error') reject(new Error(m.error.message));
      else resolve(m.result);
    };
    worker.on('message', receive);
    worker.postMessage({ v: 2, id: ++id, op, params });
  });
}
try {
  await request('hello', { protocol: { major: 2 }, client: { name: 'druckwerk', version: '1' } });
  await request('load', { variant: 'st' });
  const result = await request('slice', input);
  const bytes = typeof result.gcode === 'string' ? Buffer.from(result.gcode) : new Uint8Array(result.gcode);
  if (!bytes.length || bytes.length > 100 * 1024 ** 2) throw new Error('Invalid G-code size');
  writeFileSync('plate.gcode', bytes);
  writeFileSync('stats.json', JSON.stringify({ stats: result.stats, warnings: result.warnings || [] }));
} finally {
  await worker.terminate();
}
