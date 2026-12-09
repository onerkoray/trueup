// trueup in the browser: a reconciliation workspace. Files are read with the
// File API and handed to the WebAssembly module; nothing is sent anywhere (the
// page's Content-Security-Policy forbids network requests).
import init, { diff, apply, narrowPlan, planSql, version } from './pkg/trueup_wasm.js';

const $ = (id) => document.getElementById(id);
const fmt = new Intl.NumberFormat('en-US');
const esc = (s) => String(s ?? '').replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c]);
const files = { source: null, target: null };
// One comparison: tables, flat list of differences, the user's exclusions and decision log.
let S = null;

// ---------- values ----------
function show(v) {
  if (v == null || v.t === 'null') return null;
  const x = v.v;
  switch (v.t) {
    case 'int': case 'text': case 'uuid': case 'json': return String(x);
    case 'float': return String(x);
    case 'bool': return x ? 'true' : 'false';
    case 'decimal': {
      if (x && typeof x === 'object') {
        const d = x.digits.padStart(x.scale + 1, '0');
        const s = x.scale ? `${d.slice(0, -x.scale)}.${d.slice(-x.scale)}` : d;
        return (x.negative ? '-' : '') + s;
      }
      return String(x);
    }
    case 'bytes': return `0x${String(x).slice(0, 64)}${String(x).length > 64 ? '…' : ''}`;
    default: return typeof x === 'object' ? JSON.stringify(x) : String(x);
  }
}
const cell = (v) => { const s = show(v); return s == null ? '<span class="null">NULL</span>' : esc(s); };
const plain = (v) => show(v) ?? 'NULL';

// ---------- files ----------
function setStatus(text, error = false) { $('status').textContent = text; $('status').classList.toggle('error', error); }
function toast(text) { const t = $('toast'); t.textContent = text; t.hidden = false; clearTimeout(toast.t); toast.t = setTimeout(() => { t.hidden = true; }, 2600); }
const size = (n) => n < 1024 ? `${n} B` : n < 1048576 ? `${(n / 1024).toFixed(1)} KB` : `${(n / 1048576).toFixed(1)} MB`;
function ready() {
  const ok = !!(files.source && files.target);
  $('compare').disabled = !ok; $('compare2').disabled = !ok;
  for (const side of ['source', 'target']) {
    const f = files[side];
    $(`name-${side}`).textContent = f ? `${f.name} · ${f.label || size(f.bytes.length)}` : 'Drop a .sqlite, .db or .csv file, or choose one';
    $(`drop-${side}`).classList.toggle('ready', !!f);
    $(`chip-${side}-name`).textContent = f ? f.name : '';
  }
  $('files').hidden = !ok;
}
async function load(side, file) {
  files[side] = { name: file.name, bytes: new Uint8Array(await file.arrayBuffer()) };
  ready();
}
for (const side of ['source', 'target']) {
  const zone = $(`drop-${side}`);
  $(`file-${side}`).addEventListener('change', (e) => e.target.files[0] && load(side, e.target.files[0]));
  zone.addEventListener('dragover', (e) => { e.preventDefault(); zone.classList.add('over'); });
  zone.addEventListener('dragleave', () => zone.classList.remove('over'));
  zone.addEventListener('drop', (e) => { e.preventDefault(); zone.classList.remove('over'); if (e.dataTransfer.files[0]) load(side, e.dataTransfer.files[0]); });
}
$('swap').addEventListener('click', () => { [files.source, files.target] = [files.target, files.source]; ready(); compare(); });

function options() {
  const list = (id) => $(id).value.split(',').map((s) => s.trim()).filter(Boolean);
  const o = { profile: $('profile').value, csvKey: list('csv-key'), tables: list('tables'), ignoreCase: $('ignore-case').checked,
    emptyStringNull: $('empty-null').checked, parkUniqueSwaps: $('park').checked, sample: 20 };
  if ($('csv-table').value.trim()) o.csvTable = $('csv-table').value.trim();
  return o;
}
$('opt-btn').addEventListener('click', () => { const o = $('options'); o.hidden = !o.hidden; $('opt-btn').setAttribute('aria-expanded', String(!o.hidden)); });
document.addEventListener('mousedown', (e) => { if (!$('options').hidden && !e.target.closest('#options, #opt-btn')) { $('options').hidden = true; $('opt-btn').setAttribute('aria-expanded', 'false'); } });

// ---------- compare ----------
async function compare() {
  if (!files.source || !files.target) return;
  setStatus('Comparing…');
  for (const b of ['compare', 'compare2']) $(b).disabled = true;
  try {
    const opts = options();
    const t0 = performance.now();
    const out = JSON.parse(await diff(files.source.bytes, files.source.name, files.target.bytes, files.target.name, JSON.stringify(opts)));
    build(out, opts, performance.now() - t0);
    setStatus('');
    $('start').hidden = true; $('work').hidden = false;
    render();
  } catch (e) {
    setStatus(String(e), true);
    $('start').hidden = false; $('work').hidden = true;
  } finally { ready(); }
}
$('compare').addEventListener('click', compare);
$('compare2').addEventListener('click', compare);

// Differences come from the plan (every row) when there is one, else from the report's samples.
function build(out, opts, ms) {
  const planTables = new Map((out.plan?.tables || []).map((t, i) => [t.table.schema ? `${t.table.schema}.${t.table.name}` : t.table.name, { t, i }]));
  const tables = [], items = [];
  for (const rt of out.report.tables) {
    const name = rt.table;
    const p = planTables.get(name) || planTables.get(name.split('.').pop());
    const cols = p ? p.t.columns.map((c) => c.name) : rt.compared_columns || [];
    const keyLen = p ? p.t.key_len : (rt.key || []).length;
    const table = { name, rt, cols, keyLen, planned: !!p, items: [] };
    const push = (kind, idx, extra) => { const it = { id: `${name}|${kind}|${idx}`, table: name, kind, idx, ...extra }; table.items.push(it); items.push(it); };
    if (p) {
      p.t.inserts.forEach((row, i) => push('add', i, { row, key: row.slice(0, keyLen) }));
      p.t.deletes.forEach((row, i) => push('del', i, { row, key: row.slice(0, keyLen) }));
      p.t.updates.forEach((u, i) => push('chg', i, { old: u.old, row: u.new, key: u.old.slice(0, keyLen), changed: u.changed }));
    } else if (rt.samples) {
      (rt.samples.only_in_source || []).forEach((key, i) => push('add', i, { key, sample: true }));
      (rt.samples.only_in_target || []).forEach((key, i) => push('del', i, { key, sample: true }));
      (rt.samples.changed || []).forEach((c, i) => push('chg', i, { key: c.key, cols: c.columns, sample: true }));
    }
    tables.push(table);
  }
  S = { out, opts, ms, tables, items, excluded: new Set(), selected: new Set(), log: [], table: null, filter: 'all', col: null, q: '', cur: 0, open: null, view: [] };
  const first = tables.find((t) => t.items.length) || tables[0];
  S.table = first ? first.name : null;
}

// ---------- rendering ----------
const STATUS = { add: ['+', 'Missing', 'st-add', 'insert'], del: ['−', 'Extra', 'st-del', 'delete'], chg: ['~', 'Changed', 'st-chg', 'update'] };
const pill = (k) => `<span class="status ${STATUS[k][2]}"><i>${STATUS[k][0]}</i>${STATUS[k][1]}</span>`;
function render() { renderKpis(); renderTables(); renderPills(); renderList(); renderSql(); renderLog(); $('report').srcdoc = S.out.html; }

function renderKpis() {
  const t = S.out.report.totals;
  const equal = S.out.report.tables.reduce((a, x) => a + (x.equal || 0), 0);
  const total = equal + t.only_in_source + t.only_in_target + t.changed;
  const pct = (n) => total ? (100 * n) / total : 0;
  const kept = S.items.filter((i) => !i.sample && !S.excluded.has(i.id)).length, planned = S.items.filter((i) => !i.sample).length;
  const inSync = !S.out.differs;
  $('kpis').innerHTML = `
    <div class="kpi health"><span class="l">Status</span><b style="color:var(${inSync ? '--ok' : '--chg'})">${inSync ? '= In sync' : `${fmt.format(t.only_in_source + t.only_in_target + t.changed)} differences`}</b>
      <div class="bar"><i style="width:${pct(equal)}%;background:var(--ok)"></i><i style="width:${pct(t.only_in_source)}%;background:var(--add)"></i><i style="width:${pct(t.only_in_target)}%;background:var(--del)"></i><i style="width:${pct(t.changed)}%;background:var(--chg)"></i></div></div>
    <div class="kpi"><span class="l"><span class="status st-ok"><i>=</i>Matched</span></span><b>${fmt.format(equal)}</b><small>${total ? `${(100 * equal / total).toFixed(1)}% of ${fmt.format(total)} keys` : 'no rows'}</small></div>
    <div class="kpi"><span class="l">${pill('add')}</span><b>${fmt.format(t.only_in_source)}</b><small>only in source · insert</small></div>
    <div class="kpi"><span class="l">${pill('del')}</span><b>${fmt.format(t.only_in_target)}</b><small>only in target · delete</small></div>
    <div class="kpi"><span class="l">${pill('chg')}</span><b>${fmt.format(t.changed)}</b><small>${S.out.report.tables.flatMap((x) => x.column_changes || []).sort((a, b) => b[1] - a[1]).slice(0, 2).map(([c, n]) => `${esc(c)} ${n}`).join(' · ') || 'update'}</small></div>
    <div class="kpi"><span class="l">Plan</span><b>${S.out.plan ? `${fmt.format(kept)}<span style="font-size:13px;color:var(--muted);font-weight:500"> / ${fmt.format(planned)} rows</span>` : 'None'}</b><small>${S.out.plan ? (S.excluded.size ? `${fmt.format(S.excluded.size)} excluded by you` : `${t.tables_differing} of ${t.tables} tables · ${Math.round(S.ms)} ms`) : esc(S.out.planNote || 'no plan')}</small></div>`;
  for (const id of ['dl-plan', 'dl-sql', 'apply']) $(id).disabled = !S.out.plan || (id === 'apply' && !kept);
}

function renderTables() {
  $('tables-nav').innerHTML = `<h4>Tables · ${S.tables.length}</h4>${S.tables.map((t) => {
    const n = t.rt.only_in_source + t.rt.only_in_target + t.rt.changed;
    const skip = t.rt.status?.kind && t.rt.status.kind !== 'compared';
    return `<button data-table="${esc(t.name)}" aria-current="${t.name === S.table}" title="${esc(skip ? `${t.name}: ${t.rt.status.kind}` : t.name)}"><span class="dot ${skip ? 'skip' : n ? 'diff' : 'ok'}"></span><span class="tn">${esc(t.name)}</span><span class="tc">${skip ? 'skipped' : n ? fmt.format(n) : '='}</span></button>`;
  }).join('')}`;
}
$('tables-nav').addEventListener('click', (e) => { const b = e.target.closest('[data-table]'); if (!b) return; S.table = b.dataset.table; S.filter = 'all'; S.col = null; S.cur = 0; S.open = null; render(); closeDrawer(); });

const current = () => S.tables.find((t) => t.name === S.table);
function renderPills() {
  const t = current();
  if (!t) { $('pills').innerHTML = ''; return; }
  const c = { add: 0, del: 0, chg: 0 };
  for (const i of t.items) c[i.kind]++;
  const ex = t.items.filter((i) => S.excluded.has(i.id)).length;
  const p = (k, label, n) => `<button class="pill" data-f="${k}" aria-pressed="${S.filter === k && !S.col}">${label}<span class="n">${fmt.format(n)}</span></button>`;
  const cols = (t.rt.column_changes || []).map(([col, n]) => `<button class="pill col" data-col="${esc(col)}" aria-pressed="${S.col === col}" title="Changed rows where ${esc(col)} differs">${esc(col)}<span class="n">${n}</span></button>`).join('');
  $('pills').innerHTML = p('all', 'All differences', t.items.length) + p('add', '+ Missing', c.add) + p('del', '− Extra', c.del) + p('chg', '~ Changed', c.chg) + (ex ? p('excluded', 'Excluded', ex) : '') + cols;
}
$('pills').addEventListener('click', (e) => {
  const b = e.target.closest('.pill'); if (!b) return;
  if (b.dataset.col) { S.col = S.col === b.dataset.col ? null : b.dataset.col; S.filter = 'chg'; } else { S.filter = b.dataset.f; S.col = null; }
  S.cur = 0; renderPills(); renderList();
});
let qt;
$('q').addEventListener('input', () => { clearTimeout(qt); qt = setTimeout(() => { S.q = $('q').value.trim().toLowerCase(); S.cur = 0; renderList(); }, 120); });

function summary(t, it) {
  const name = (i) => esc(t.cols[i] ?? `#${i + 1}`);
  if (it.kind === 'chg') {
    if (it.sample) return it.cols.slice(0, 3).map(([c, a, b]) => `<b>${esc(c)}</b> <span class="from">${cell(b)}</span> → <span class="to">${cell(a)}</span>`).join(' · ');
    const parts = it.changed.slice(0, 3).map((i) => `<b>${name(i)}</b> <span class="from">${cell(it.old[i])}</span> → <span class="to">${cell(it.row[i])}</span>`);
    return parts.join(' · ') + (it.changed.length > 3 ? ` · +${it.changed.length - 3}` : '');
  }
  if (it.sample) return '<span>row sampled by the report; no plan</span>';
  return it.row.slice(t.keyLen).slice(0, 4).map((v, k) => `<b>${name(k + t.keyLen)}</b> ${cell(v)}`).join(' · ');
}
function rowsFor(t) {
  return t.items.filter((it) => {
    if (S.filter === 'excluded') { if (!S.excluded.has(it.id)) return false; }
    else if (S.filter !== 'all' && it.kind !== S.filter) return false;
    if (S.col && !(it.kind === 'chg' && (it.sample ? it.cols.some((c) => c[0] === S.col) : it.changed.some((i) => t.cols[i] === S.col)))) return false;
    if (S.q) {
      const text = [...(it.key || []), ...(it.row || []), ...(it.old || [])].map(plain).join(' ').toLowerCase();
      if (!text.includes(S.q)) return false;
    }
    return true;
  });
}
const H = 40;
function renderList() {
  const t = current();
  $('grid-head').innerHTML = `<input type="checkbox" class="box" id="all" aria-label="Select all shown rows"><span>Status</span><span>Key${t && t.keyLen ? ` · ${esc(t.cols.slice(0, t.keyLen).join(', '))}` : ''}</span><span>Difference</span><span style="text-align:right">Plan</span>`;
  if (!t) { $('rows-body').innerHTML = '<div class="empty"><b>No tables to compare.</b></div>'; return; }
  S.view = rowsFor(t);
  const body = $('rows-body'), box = $('rows');
  body.style.height = `${S.view.length * H}px`;
  if (!S.view.length) {
    const none = !t.items.length;
    body.innerHTML = `<div class="empty"><b>${none ? (t.rt.status?.kind && t.rt.status.kind !== 'compared' ? `${esc(t.name)} was skipped` : `= ${esc(t.name)} is in sync`) : 'Nothing matches these filters'}</b>${none ? (t.rt.status?.reason ? esc(t.rt.status.reason) : `${fmt.format(t.rt.equal || 0)} rows match.`) : 'Clear the filter or choose another pill.'}</div>`;
    body.style.height = 'auto';
  }
  $('all').checked = S.view.length > 0 && S.view.every((i) => S.selected.has(i.id));
  $('all').onchange = () => { for (const i of S.view) $('all').checked ? S.selected.add(i.id) : S.selected.delete(i.id); drawRows(); renderSel(); };
  drawRows();
  renderSel();
}
function drawRows() {
  const t = current(), box = $('rows'), body = $('rows-body');
  if (!S.view.length) return;
  const from = Math.max(0, Math.floor(box.scrollTop / H) - 8), to = Math.min(S.view.length, from + Math.ceil(box.clientHeight / H) + 16);
  let html = '';
  for (let n = from; n < to; n++) {
    const it = S.view[n], ex = S.excluded.has(it.id);
    html += `<div class="row${n === S.cur ? ' cur' : ''}${ex ? ' excluded' : ''}" style="top:${n * H}px" data-n="${n}" role="row" aria-selected="${S.selected.has(it.id)}">
      <input type="checkbox" class="box" data-sel="${n}" ${S.selected.has(it.id) ? 'checked' : ''} aria-label="Select row">${pill(it.kind)}
      <span class="key">${(it.key || []).map(cell).join(', ')}</span><span class="sum">${summary(t, it)}</span>
      <span class="act">${it.sample ? 'sample' : ex ? 'excluded' : STATUS[it.kind][3]}</span></div>`;
  }
  body.innerHTML = html;
}
$('rows').addEventListener('scroll', () => requestAnimationFrame(drawRows), { passive: true });
$('rows').addEventListener('click', (e) => {
  const c = e.target.closest('[data-sel]');
  if (c) { const it = S.view[+c.dataset.sel]; c.checked ? S.selected.add(it.id) : S.selected.delete(it.id); drawRows(); renderSel(); return; }
  const r = e.target.closest('.row'); if (!r) return;
  S.cur = +r.dataset.n; openDrawer(S.view[S.cur]); drawRows();
});

// ---------- selection bar, exclusions, decision log ----------
function renderSel() {
  const n = S.selected.size, bar = $('selbar');
  if (!n) { bar.hidden = true; return; }
  const items = S.items.filter((i) => S.selected.has(i.id) && !i.sample);
  const ex = items.filter((i) => S.excluded.has(i.id)).length;
  bar.hidden = false;
  bar.innerHTML = `<b>${fmt.format(n)}</b> selected${items.length ? ` · ${fmt.format(items.length - ex)} in plan, ${fmt.format(ex)} excluded` : ''}
    <button class="btn" data-bulk="exclude" ${items.length - ex ? '' : 'disabled'}>Exclude <kbd>X</kbd></button><button class="btn" data-bulk="include" ${ex ? '' : 'disabled'}>Include</button><button class="btn" data-bulk="clear">Clear</button>`;
}
$('selbar').addEventListener('click', (e) => {
  const b = e.target.closest('[data-bulk]'); if (!b) return;
  const ids = S.items.filter((i) => S.selected.has(i.id) && !i.sample).map((i) => i.id);
  if (b.dataset.bulk === 'clear') S.selected.clear();
  else decide(b.dataset.bulk, ids);
  if (b.dataset.bulk !== 'clear') S.selected.clear();
  drawRows(); renderSel(); $('all').checked = false;
});
function decide(action, ids, label) {
  const change = ids.filter((id) => (action === 'exclude') !== S.excluded.has(id));
  if (!change.length) return;
  for (const id of change) action === 'exclude' ? S.excluded.add(id) : S.excluded.delete(id);
  S.log.unshift({ at: new Date(), action, ids: change, label: label || `${change.length} row${change.length === 1 ? '' : 's'}` });
  toast(`${action === 'exclude' ? 'Excluded' : 'Included'} ${change.length} row${change.length === 1 ? '' : 's'} ${action === 'exclude' ? 'from' : 'in'} the plan`);
  afterDecision();
}
function afterDecision() { renderKpis(); renderPills(); if (S.filter === 'excluded') renderList(); else drawRows(); renderSql(); renderLog(); if (S.open) openDrawer(S.open); }
function renderLog() {
  $('log-count').textContent = S.log.length;
  $('log').innerHTML = S.log.length ? S.log.map((e, k) => `<li class="${e.undone ? 'undone' : ''}"><time>${e.at.toTimeString().slice(0, 8)}</time><span>${e.action === 'exclude' ? 'Excluded' : 'Included'} ${esc(e.label)}</span>${e.undone ? '<span class="act">undone</span>' : `<button class="btn" data-undo="${k}">Undo</button>`}</li>`).join('')
    : '<li><span></span><span style="color:var(--muted)">Every difference is in the plan. Exclude rows with <kbd>X</kbd> or the selection bar; each decision is listed here and can be undone.</span></li>';
}
$('log').addEventListener('click', (e) => {
  const b = e.target.closest('[data-undo]'); if (!b) return;
  const entry = S.log[+b.dataset.undo]; entry.undone = true;
  for (const id of entry.ids) entry.action === 'exclude' ? S.excluded.delete(id) : S.excluded.add(id);
  toast('Undone'); afterDecision();
});

// ---------- plan (narrowed to the kept rows) ----------
function keep(only) {
  const by = new Map();
  for (const it of S.items) {
    if (it.sample || S.excluded.has(it.id) || (only && it.id !== only)) continue;
    const k = by.get(it.table) || { table: it.table, inserts: [], updates: [], deletes: [] };
    ({ add: k.inserts, chg: k.updates, del: k.deletes })[it.kind].push(it.idx);
    by.set(it.table, k);
  }
  return JSON.stringify([...by.values()]);
}
function plan(only) {
  const full = JSON.stringify(S.out.plan);
  if (!only && !S.excluded.size) return full;
  return narrowPlan(full, keep(only));
}
function highlightSql(sql) {
  const kw = (t) => esc(t).replace(/\b(INSERT INTO|VALUES|UPDATE|SET|WHERE|DELETE FROM|AND|BEGIN|COMMIT|PRAGMA|IS NULL)\b/g, '<span class="k">$1</span>');
  return sql.split('\n').map((line) => {
    if (line.trimStart().startsWith('--')) return `<span class="c">${esc(line)}</span>`;
    return line.split(/('(?:[^']|'')*')/).map((part, i) => i % 2 ? `<span class="s">${esc(part)}</span>` : kw(part)).join('');
  }).join('\n');
}
function renderSql() {
  if (!S.out.plan) { $('sql').textContent = `-- ${S.out.planNote || 'no plan'}`; return; }
  try { $('sql').innerHTML = highlightSql(S.excluded.size ? planSql(plan()) : S.out.sql); }
  catch (e) { $('sql').textContent = `-- ${e}`; }
}

// ---------- drawer ----------
function charDiff(a, b) {
  if (a == null || b == null || a.length > 400 || b.length > 400) return [cellText(a), cellText(b)];
  let p = 0; while (p < a.length && p < b.length && a[p] === b[p]) p++;
  let s = 0; while (s < a.length - p && s < b.length - p && a[a.length - 1 - s] === b[b.length - 1 - s]) s++;
  const mid = (x, tag) => `${esc(x.slice(0, p))}<${tag}>${esc(x.slice(p, x.length - s))}</${tag}>${esc(x.slice(x.length - s))}`;
  return [mid(a, 'ins'), mid(b, 'del')];
}
const cellText = (s) => s == null ? '<span class="null">NULL</span>' : esc(s);
function openDrawer(it) {
  S.open = it;
  const t = S.tables.find((x) => x.name === it.table);
  const d = $('drawer'); d.hidden = false;
  let rows = '';
  if (it.sample) {
    rows = it.kind === 'chg' ? it.cols.map(([c, a, b]) => `<tr class="ch"><td class="c">${esc(c)}</td><td>${cell(a)}</td><td>${cell(b)}</td></tr>`).join('')
      : (it.key || []).map((v, i) => `<tr class="key"><td class="c">${esc(t.cols[i] ?? `#${i + 1}`)}</td><td>${it.kind === 'add' ? cell(v) : '—'}</td><td>${it.kind === 'del' ? cell(v) : '—'}</td></tr>`).join('');
  } else {
    rows = t.cols.map((c, i) => {
      const src = it.kind === 'del' ? null : it.row[i], tgt = it.kind === 'add' ? null : it.kind === 'chg' ? it.old[i] : it.row[i];
      const changed = it.kind === 'chg' && it.changed.includes(i);
      const [a, b] = changed && (src?.t === 'text' || tgt?.t === 'text') ? charDiff(show(src), show(tgt)) : [it.kind === 'del' ? '<span class="null">absent</span>' : cell(src), it.kind === 'add' ? '<span class="null">absent</span>' : cell(tgt)];
      return `<tr class="${changed ? 'ch' : ''}${i < t.keyLen ? ' key' : ''}"><td class="c">${esc(c)}</td><td>${a}</td><td>${b}</td></tr>`;
    }).join('');
  }
  let sql = '';
  if (!it.sample && S.out.plan) {
    try { sql = planSql(plan(it.id)).split('\n').filter((l) => l && !l.startsWith('--') && !/^(BEGIN|COMMIT|PRAGMA)/.test(l)).join('\n'); }
    catch (e) { sql = `-- ${e}`; }
  }
  const ex = S.excluded.has(it.id);
  d.innerHTML = `<div class="dh"><div>${pill(it.kind)}<div class="k">${esc(t.name)} · ${(it.key || []).map(plain).map(esc).join(', ')}</div></div><button class="iconbtn close" id="dclose" aria-label="Close details (Esc)">✕</button></div>
    <div class="db"><table class="cmp"><colgroup><col style="width:28%"><col><col></colgroup><thead><tr><th>Column</th><th>Source</th><th>Target</th></tr></thead><tbody>${rows}</tbody></table>
    ${sql ? `<div class="sub">Statement ${ex ? '<span class="status st-del"><i>×</i>excluded</span>' : ''}<span class="spacer"></span><button class="btn" id="copysql" style="height:26px;font-size:12px">Copy</button></div><pre class="rowsql">${highlightSql(sql)}</pre>` : ''}
    ${it.sample ? '<p style="color:var(--muted);font-size:12.5px">The report sampled this row; no plan was produced for this table, so there is nothing to apply.</p>' : `<div class="dactions"><button class="btn" id="dtoggle">${ex ? 'Include in plan' : 'Exclude from plan'} <kbd>X</kbd></button><button class="btn" id="dnext">Next <kbd>↓</kbd></button></div>`}</div>`;
  $('dclose').onclick = closeDrawer;
  if ($('dtoggle')) $('dtoggle').onclick = () => decide(ex ? 'include' : 'exclude', [it.id], `${STATUS[it.kind][3]} ${(it.key || []).map(plain).join(', ')} in ${t.name}`);
  if ($('dnext')) $('dnext').onclick = () => move(1);
  if ($('copysql')) $('copysql').onclick = () => navigator.clipboard?.writeText(sql).then(() => toast('Statement copied'));
}
function closeDrawer() { $('drawer').hidden = true; if (S) S.open = null; }
function move(dir) {
  if (!S?.view.length) return;
  S.cur = Math.max(0, Math.min(S.view.length - 1, S.cur + dir));
  const box = $('rows'), y = S.cur * H;
  if (y < box.scrollTop) box.scrollTop = y; else if (y + H > box.scrollTop + box.clientHeight) box.scrollTop = y + H - box.clientHeight;
  drawRows();
  if (!$('drawer').hidden) openDrawer(S.view[S.cur]);
}

// ---------- keyboard triage ----------
addEventListener('keydown', (e) => {
  if (!S || $('work').hidden) return;
  const typing = /input|select|textarea/i.test(document.activeElement?.tagName) && document.activeElement.type !== 'checkbox';
  if (e.key === 'Escape') { if (document.querySelector('.keysheet')) document.querySelector('.keysheet').remove(); else closeDrawer(); return; }
  if (typing) return;
  const it = S.view[S.cur];
  if (e.key === 'ArrowDown' || e.key === 'j') { e.preventDefault(); move(1); }
  else if (e.key === 'ArrowUp' || e.key === 'k') { e.preventDefault(); move(-1); }
  else if (e.key === 'Enter' && it) { e.preventDefault(); openDrawer(it); }
  else if ((e.key === 'x' || e.key === 'X') && S.selected.size) { e.preventDefault(); $('selbar').querySelector('[data-bulk=exclude]:not(:disabled), [data-bulk=include]:not(:disabled)')?.click(); }
  else if ((e.key === 'x' || e.key === 'X') && it && !it.sample) { e.preventDefault(); const t = current(); decide(S.excluded.has(it.id) ? 'include' : 'exclude', [it.id], `${STATUS[it.kind][3]} ${(it.key || []).map(plain).join(', ')} in ${t.name}`); }
  else if (e.key === ' ' && it) { e.preventDefault(); S.selected.has(it.id) ? S.selected.delete(it.id) : S.selected.add(it.id); drawRows(); renderSel(); }
  else if (e.key === '/') { e.preventDefault(); $('q').focus(); }
  else if (e.key === '?') keysheet();
});
function keysheet() {
  const k = document.createElement('div'); k.className = 'keysheet';
  k.innerHTML = `<div role="dialog" aria-label="Keyboard shortcuts"><h3>Keyboard</h3><dl>
    <dt><kbd>↓</kbd> <kbd>↑</kbd> or <kbd>j</kbd> <kbd>k</kbd></dt><dd>Move between differences</dd><dt><kbd>Enter</kbd></dt><dd>Open the side-by-side view</dd>
    <dt><kbd>X</kbd></dt><dd>Exclude or include the row in the plan</dd><dt><kbd>Space</kbd></dt><dd>Select the row</dd>
    <dt><kbd>/</kbd></dt><dd>Filter by key or value</dd><dt><kbd>Esc</kbd></dt><dd>Close</dd></dl></div>`;
  k.addEventListener('click', (e) => { if (e.target === k) k.remove(); });
  document.body.append(k);
}
$('keys').addEventListener('click', keysheet);

// ---------- tabs, downloads, apply ----------
for (const b of document.querySelectorAll('[role=tab]')) b.addEventListener('click', () => {
  for (const x of document.querySelectorAll('[role=tab]')) x.setAttribute('aria-selected', String(x === b));
  for (const t of ['diff', 'sql', 'report', 'log']) $(`tab-${t}`).hidden = t !== b.dataset.tab;
});
function download(name, data, type) {
  const url = URL.createObjectURL(new Blob([data], { type }));
  const a = Object.assign(document.createElement('a'), { href: url, download: name });
  document.body.append(a); a.click(); a.remove(); setTimeout(() => URL.revokeObjectURL(url), 1000);
}
const guard = (fn) => () => { try { fn(); } catch (e) { toast(String(e)); } };
$('dl-plan').addEventListener('click', guard(() => download('trueup-plan.json', plan(), 'application/json')));
$('dl-sql').addEventListener('click', guard(() => download('trueup-plan.sql', S.excluded.size ? planSql(plan()) : S.out.sql, 'text/plain')));
$('dl-report').addEventListener('click', () => download('trueup-report.json', JSON.stringify(S.out.report, null, 2), 'application/json'));
$('apply').addEventListener('click', async () => {
  try {
    const target = files.target;
    const r = await apply(target.bytes, target.name, plan(), JSON.stringify(S.opts));
    const dot = target.name.lastIndexOf('.');
    const name = dot > 0 ? `${target.name.slice(0, dot)}.patched${target.name.slice(dot)}` : `${target.name}.patched`;
    download(name, r.file, 'application/octet-stream');
    toast(`Applied ${r.statements} statement(s) to ${r.rows} row(s); downloaded ${name}`);
  } catch (e) { toast(`Not applied: ${e}`); }
});

// ---------- example, theme, start ----------
$('example').addEventListener('click', () => {
  const enc = new TextEncoder();
  files.source = { name: 'cities-2026.csv', label: 'example', bytes: enc.encode('plate,city,population,region\n6,Ankara,5864049,İç Anadolu\n34,İstanbul,15701602,Marmara\n35,İzmir,4479525,Ege\n62,Tunceli,89317,Doğu Anadolu\n65,Van,1127612,Doğu Anadolu\n') };
  files.target = { name: 'cities-2025.csv', label: 'example', bytes: enc.encode('plate,city,population,region\n6,Ankara,5803482,İç Anadolu\n34,istanbul,15655924,Marmara\n35,İzmir,4479525,Ege\n36,Kars,274829,Doğu Anadolu\n62,Tunceli,89317,Doğu Anadolu\n') };
  ready(); compare();
});
$('theme').addEventListener('click', () => {
  const t = document.documentElement.dataset.theme === 'light' ? 'dark' : 'light';
  document.documentElement.dataset.theme = t;
  try { localStorage.setItem('trueup-theme', t); } catch { /* storage unavailable */ }
});

try { await init(); $('version').textContent = `trueup ${version()} in WebAssembly`; }
catch (e) { setStatus(`Could not load the WebAssembly module: ${e}`, true); }
