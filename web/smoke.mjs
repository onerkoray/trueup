// Node smoke test of the built module: node web/smoke.mjs (after wasm-bindgen).
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import init, { diff, apply, version } from './pkg/trueup_wasm.js';

await init({ module_or_path: readFileSync(new URL('./pkg/trueup_wasm_bg.wasm', import.meta.url)) });
const enc = new TextEncoder();
const source = enc.encode('id,name,qty\n1,Ankara,10\n2,İzmir,\n4,Van,7\n');
const target = enc.encode('id,name,qty\n1,Ankara,10\n2,izmir,3\n3,Kars,1\n');
const out = JSON.parse(await diff(source, 'new.csv', target, 'old.csv', '{}'));
assert.equal(out.differs, true);
assert.deepEqual([out.report.totals.only_in_source, out.report.totals.only_in_target, out.report.totals.changed], [1, 1, 1]);
assert.match(out.sql, /INSERT INTO "data"/);
const applied = await apply(target, 'old.csv', JSON.stringify(out.plan), '{}');
assert.equal(new TextDecoder().decode(applied.file), 'id,name,qty\n1,Ankara,10\n2,İzmir,\n4,Van,7\n');
const again = JSON.parse(await diff(source, 'new.csv', applied.file, 'old.csv', '{}'));
assert.equal(again.differs, false);
await assert.rejects(diff(enc.encode('x'), 'a.db', target, 'old.csv', '{}'), /not a SQLite database/);
console.log(`trueup ${version()} in WebAssembly: diff, plan and apply OK`);
