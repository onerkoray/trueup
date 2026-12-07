// trueup in the browser. The files are read with the File API and handed to
// the WebAssembly module; nothing is sent anywhere (the page's CSP forbids it).
import init, { diff, apply, version } from './pkg/trueup_wasm.js';

const $ = (id) => document.getElementById(id);
const files = { source: null, target: null };
let last = null; // { outcome, options }

function setStatus(text, error = false) {
  $('status').textContent = text;
  $('status').classList.toggle('error', error);
}

async function load(side, file) {
  files[side] = { name: file.name, bytes: new Uint8Array(await file.arrayBuffer()) };
  $(`name-${side}`).textContent = `${file.name} · ${formatBytes(file.size)}`;
  $(`drop-${side}`).classList.add('ready');
  $('compare').disabled = !(files.source && files.target);
}

function formatBytes(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

for (const side of ['source', 'target']) {
  const zone = $(`drop-${side}`);
  $(`file-${side}`).addEventListener('change', (e) => e.target.files[0] && load(side, e.target.files[0]));
  zone.addEventListener('dragover', (e) => { e.preventDefault(); zone.classList.add('over'); });
  zone.addEventListener('dragleave', () => zone.classList.remove('over'));
  zone.addEventListener('drop', (e) => {
    e.preventDefault();
    zone.classList.remove('over');
    if (e.dataTransfer.files[0]) load(side, e.dataTransfer.files[0]);
  });
}

function options() {
  const list = (id) => $(id).value.split(',').map((s) => s.trim()).filter(Boolean);
  const o = {
    profile: $('profile').value,
    csvKey: list('csv-key'),
    tables: list('tables'),
    ignoreCase: $('ignore-case').checked,
    emptyStringNull: $('empty-null').checked,
    parkUniqueSwaps: $('park').checked,
  };
  if ($('csv-table').value.trim()) o.csvTable = $('csv-table').value.trim();
  return o;
}

function download(name, data, type) {
  const url = URL.createObjectURL(new Blob([data], { type }));
  const a = Object.assign(document.createElement('a'), { href: url, download: name });
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

function showTab(name) {
  for (const b of document.querySelectorAll('[role=tab]')) b.setAttribute('aria-selected', String(b.dataset.tab === name));
  for (const t of ['report', 'sql', 'text']) $(`tab-${t}`).hidden = t !== name;
}
for (const b of document.querySelectorAll('[role=tab]')) b.addEventListener('click', () => showTab(b.dataset.tab));

async function compare() {
  setStatus('Comparing…');
  $('compare').disabled = true;
  try {
    const opts = options();
    const started = performance.now();
    const outcome = JSON.parse(await diff(files.source.bytes, files.source.name, files.target.bytes, files.target.name, JSON.stringify(opts)));
    last = { outcome, options: opts };
    render(outcome, performance.now() - started);
    setStatus('');
  } catch (e) {
    setStatus(String(e), true);
  } finally {
    $('compare').disabled = false;
  }
}

function render(outcome, ms) {
  const t = outcome.report.totals;
  const summary = $('summary');
  summary.replaceChildren();
  const head = document.createElement('p');
  head.className = outcome.differs ? 'differs' : 'same';
  head.textContent = outcome.differs
    ? `${t.tables_differing} of ${t.tables} table(s) differ`
    : `No differences in ${t.tables} table(s)`;
  const detail = document.createElement('p');
  detail.textContent = `${t.rows_compared.toLocaleString()} rows compared · ${t.only_in_source} only in source · ${t.only_in_target} only in target · ${t.changed} changed · ${Math.round(ms)} ms`;
  summary.append(head, detail);
  if (outcome.planNote) {
    const note = document.createElement('p');
    note.className = 'note';
    note.textContent = outcome.planNote;
    summary.append(note);
  }
  $('report').srcdoc = outcome.html;
  $('sql').textContent = outcome.sql ?? '-- no plan';
  $('text').textContent = outcome.text;
  for (const id of ['dl-plan', 'dl-sql']) $(id).disabled = !outcome.plan;
  $('apply').disabled = !outcome.plan || !outcome.differs;
  $('result').hidden = false;
  showTab('report');
}

$('compare').addEventListener('click', compare);
$('dl-html').addEventListener('click', () => download('trueup-report.html', last.outcome.html, 'text/html'));
$('dl-json').addEventListener('click', () => download('trueup-report.json', JSON.stringify(last.outcome.report, null, 2), 'application/json'));
$('dl-plan').addEventListener('click', () => download('trueup-plan.json', JSON.stringify(last.outcome.plan, null, 2), 'application/json'));
$('dl-sql').addEventListener('click', () => download('trueup-plan.sql', last.outcome.sql, 'text/plain'));
$('apply').addEventListener('click', async () => {
  setStatus('Applying…');
  try {
    const target = files.target;
    const r = await apply(target.bytes, target.name, JSON.stringify(last.outcome.plan), JSON.stringify(last.options));
    const dot = target.name.lastIndexOf('.');
    const name = dot > 0 ? `${target.name.slice(0, dot)}.patched${target.name.slice(dot)}` : `${target.name}.patched`;
    download(name, r.file, 'application/octet-stream');
    setStatus(`Applied ${r.statements} statement(s), ${r.rows} row(s); downloaded ${name}.`);
  } catch (e) {
    setStatus(String(e), true);
  }
});

$('example').addEventListener('click', () => {
  const enc = new TextEncoder();
  files.source = { name: 'cities-2026.csv', bytes: enc.encode('plate,city,population,region\n6,Ankara,5864049,İç Anadolu\n34,İstanbul,15701602,Marmara\n35,İzmir,4479525,Ege\n62,Tunceli,89317,Doğu Anadolu\n65,Van,1127612,Doğu Anadolu\n') };
  files.target = { name: 'cities-2025.csv', bytes: enc.encode('plate,city,population,region\n6,Ankara,5803482,İç Anadolu\n34,istanbul,15655924,Marmara\n35,İzmir,4479525,Ege\n36,Kars,274829,Doğu Anadolu\n62,Tunceli,89317,Doğu Anadolu\n') };
  for (const side of ['source', 'target']) {
    $(`name-${side}`).textContent = `${files[side].name} · example`;
    $(`drop-${side}`).classList.add('ready');
  }
  $('compare').disabled = false;
  compare();
});

try {
  await init();
  $('version').textContent = `Version ${version()}.`;
} catch (e) {
  setStatus(`Could not load the WebAssembly module: ${e}`, true);
}
