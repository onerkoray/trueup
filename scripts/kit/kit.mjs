#!/usr/bin/env node
// korayoner.dev site kit: stamps the shared parts of a project page and
// checks that they are current.
//
//   node kit.mjs stamp DIR    write the stamped regions, kit.css and favicon.svg
//   node kit.mjs check DIR    exit 1 if anything stamp would write differs, or a file is missing
//   node kit.mjs icons DIR    draw favicon.ico, favicon-96.png, apple-touch-icon.png
//                             and og.png (needs @resvg/resvg-js and TTF fonts; see README)
//
// DIR holds index.html, kit.json and mark.svg. Source:
// https://github.com/onerkoray/onerkoray/tree/main/site-kit — do not edit a
// vendored copy; change the kit, then stamp every site.
import { readFileSync, writeFileSync, existsSync } from "node:fs";
import { createHash } from "node:crypto";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

export const KIT_VERSION = "1";
const HERE = dirname(fileURLToPath(import.meta.url));
const TILE = "#14171d";

// The projects, in the order the footer lists them. A mark is the inside of a
// 32-unit tile; the tile itself (#14171d, rx 7) is added when drawn.
export const FAMILY = [
  { id: "asof", name: "asof", url: "https://asof.korayoner.dev/", line: "effective-dated rules, as they were known",
    repo: "onerkoray/asof-contract", licence: "Apache-2.0", group: "Verification", detail: "Check which rule applied on a given date and what was known when a decision was made. Catch retroactive edits in CI.", tags: "asof-contract · Timeline · Rust", sample: "Rate history", columns: ["Effective","Recorded","Rate"], rows: [["Jan 01","Jan 01","4%"],["Jul 01","Jul 01","6%"],["Jul 01","Jul 04","5%"]], related: "claimtrace",
    mark: `<path d="M7 25V7M7 25h18" stroke="#8b919a" stroke-width="2.5" fill="none" stroke-linecap="round"/><rect x="11" y="15" width="7" height="6" rx="1.5" fill="#7d93f0"/><rect x="18" y="10" width="6" height="5" rx="1.5" fill="#c88626"/>` },
  { id: "blastmap", name: "blastmap", url: "https://blastmap.korayoner.dev/", line: "what fails when a provider does",
    repo: "onerkoray/blastmap", licence: "Apache-2.0 · data CC BY 4.0", group: "Research", detail: "Explore how sites depend on DNS, hosting and CDN providers. Compare measurements and trace shared dependencies.", tags: "DNS · CDN · Snapshots", sample: "Provider overlap", columns: ["Site","DNS","CDN"], rows: [["a.test","Alpha","Beta"],["b.test","Alpha","Delta"],["c.test","Delta","Beta"]], related: "wordtrail",
    mark: `<circle cx="16" cy="16" r="10" fill="none" stroke="#8b919a" stroke-width="2"/><circle cx="16" cy="16" r="5.5" fill="none" stroke="#c88626" stroke-width="2"/><circle cx="16" cy="16" r="2" fill="#7d93f0"/>` },
  { id: "claimtrace", name: "ClaimTrace", url: "https://claimtrace.korayoner.dev/", line: "find published numbers that no longer match their data",
    repo: "onerkoray/claimtrace", licence: "MIT", group: "Verification", detail: "Check numbers in Markdown against JSON or CSV. See which figures need an update before publishing.", tags: "Markdown · CSV · CI", sample: "Publication check", columns: ["Claim","Published","Source"], rows: [["Regions","12","12"],["Entries","420","438"],["Sources","5","5"]], related: "asof",
    mark: `<path d="M7 10h11M7 16h8M7 22h11" stroke="#8b919a" stroke-width="2.2" stroke-linecap="round" fill="none"/><circle cx="23" cy="16" r="4" fill="none" stroke="#c88626" stroke-width="2.2"/><path d="M15 16h4" stroke="#c88626" stroke-width="2.2"/>` },
  { id: "cloakdb", name: "CloakDB", url: "https://cloakdb.korayoner.dev/", line: "masking policies for test data",
    repo: "onerkoray/cloakdb", licence: "Apache-2.0", group: "Databases", detail: "Design a masking policy in Studio. Use the self-hosted service for approvals, access controls and signed reports.", tags: "Test data · Policy · Studio", sample: "Masking policy", columns: ["Field","Rule","Preview"], rows: [["name","Replace","M. Reed"],["email","Mask","a@x.test"],["id","Keep","104"]], related: "stunt",
    mark: `<circle cx="16" cy="16" r="9" fill="none" stroke="#7d93f0" stroke-width="3"/><circle cx="16" cy="16" r="3" fill="#c88626"/>` },
  { id: "config-replay", name: "Config Replay", url: "https://config-replay.korayoner.dev/", line: "what an upgrade changes when your config does not",
    repo: "onerkoray/config-replay", licence: "MIT", group: "Databases", detail: "Compare effective configuration before and after an upgrade, including defaults you never set.", tags: "PostgreSQL · MySQL · Configuration", sample: "Upgrade review", columns: ["Setting","Before","After"], rows: [["cache","64 MB","64 MB"],["timeout","30 s","15 s"],["logging","on","on"]], related: "trueup",
    mark: `<rect x="6" y="8" width="9" height="16" rx="2" fill="#7d93f0"/><rect x="17" y="8" width="9" height="16" rx="2" fill="none" stroke="#c88626" stroke-width="2"/>` },
  { id: "locale-cases", name: "Locale Cases", url: "https://locale-cases.korayoner.dev/", line: "does your stack get the letters right?",
    repo: "onerkoray/locale-cases", licence: "MIT", group: "Verification", detail: "Run the same text examples across runtimes and databases to compare search, sorting and Unicode behavior.", tags: "Unicode · Collation · CSV", sample: "Case mapping", columns: ["Input","English","Turkish"], rows: [["istanbul","ISTANBUL","İSTANBUL"],["Izmir","izmir","ızmir"],["i","I","İ"]], related: "wordtrail",
    mark: `<circle cx="11" cy="8.6" r="1.9" fill="#e7e9ee"/><rect x="9.5" y="12" width="3" height="12" rx="1.2" fill="#e7e9ee"/><rect x="19.5" y="14" width="3" height="10" rx="1.2" fill="#c88626"/>` },
  { id: "stunt", name: "Stunt", url: "https://stunt.korayoner.dev/", line: "production-shaped data, without production data",
    repo: "onerkoray/stuntdb", licence: "Apache-2.0", group: "Databases", detail: "Make a smaller test database. Keep related rows together, mask sensitive fields and check the copy before writing it.", tags: "Subsetting · Masking · CLI", sample: "Subset preview", columns: ["Table","Source","Copy"], rows: [["customers","2,000","12"],["orders","7,600","48"],["items","21,000","125"]], related: "cloakdb",
    mark: `<rect x="6" y="7" width="13" height="15" rx="2.5" fill="#e7e9ee"/><rect x="13" y="11" width="13" height="15" rx="2.5" fill="none" stroke="#7d93f0" stroke-width="2" stroke-dasharray="3 2.4"/>` },
  { id: "translationum", name: "Translationum", url: "https://translationum.korayoner.dev/", line: "after UNESCO’s Index Translationum",
    repo: "onerkoray/translationum", licence: "Apache-2.0 · data CC BY 4.0", group: "Research", detail: "Explore translated works across national library catalogues. Inspect matching evidence and coverage limits.", tags: "Books · BnF · DNB", sample: "Catalogue comparison", columns: ["Work","BnF","DNB"], rows: [["A","Found","Found"],["B","Found","—"],["C","—","Found"]], related: "wordtrail",
    mark: `<clipPath id="kd-tr"><rect x="7" y="7" width="18" height="18" rx="4"/></clipPath><g clip-path="url(#kd-tr)"><path d="M7 7h18L7 25z" fill="#7d93f0"/><path d="M25 7v18H7z" fill="#c88626"/></g><rect x="13" y="13" width="6" height="6" rx="1.5" fill="#14171d"/>` },
  { id: "trueup", name: "trueup", url: "https://trueup.korayoner.dev/", line: "compare two databases, keep the fixes you choose",
    repo: "onerkoray/trueup", licence: "Apache-2.0", group: "Databases", detail: "Compare two databases row by row. Review a SQL plan and choose which changes to apply or undo.", tags: "SQLite · PostgreSQL · MySQL · MariaDB · SQL Server", sample: "Inventory diff", columns: ["SKU","Source","Target"], rows: [["AX-14","24","24"],["BR-02","18","12"],["CF-71","6","—"]], related: "stunt",
    mark: `<path d="M7 9.5h6.5M7 14h9M7 18.5h6M7 23h9" stroke="#8b919a" stroke-width="2" stroke-linecap="round" fill="none"/><path d="m16.5 17.5 3.5 3.5 6-8" stroke="#c88626" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/>` },
  { id: "veri", name: "Türkiye Verisi", url: "https://veri.korayoner.dev/", line: "international data on Türkiye, with sources",
    repo: "onerkoray/veri-korayoner", licence: "MIT · source-specific data licences", group: "Research", detail: "Compare international indicators for Türkiye with peer countries. Inspect sources, dates and revisions for each series.", tags: "Türkiye · Indicators · Revisions", sample: "Revision history", columns: ["Period","First","Revised"], rows: [["Q1","2.1%","2.1%"],["Q2","2.8%","2.6%"],["Q3","3.0%","3.1%"]], related: "asof", lang: "tr",
    mark: `<g fill="#8b919a"><rect x="6" y="6" width="5.6" height="5.6" rx="1.5" fill-opacity=".3"/><rect x="13.2" y="6" width="5.6" height="5.6" rx="1.5" fill-opacity=".62"/><rect x="6" y="13.2" width="5.6" height="5.6" rx="1.5" fill-opacity=".62"/><rect x="20.4" y="13.2" width="5.6" height="5.6" rx="1.5" fill-opacity=".3"/><rect x="13.2" y="20.4" width="5.6" height="5.6" rx="1.5" fill-opacity=".62"/><rect x="20.4" y="20.4" width="5.6" height="5.6" rx="1.5" fill-opacity=".3"/></g><rect x="6" y="20.4" width="5.6" height="5.6" rx="1.5" fill="#7d93f0"/><rect x="13.2" y="13.2" width="5.6" height="5.6" rx="1.5" fill="#7d93f0"/><rect x="20.4" y="6" width="5.6" height="5.6" rx="1.5" fill="#c88626"/>` },
  { id: "wordtrail", name: "wordtrail", url: "https://wordtrail.korayoner.dev/", line: "where words come from",
    repo: "onerkoray/wordtrail", licence: "Apache-2.0 · data CC BY-SA 4.0", group: "Research", detail: "Trace a word through languages, compare shared ancestors and inspect the Wiktionary evidence behind each step.", tags: "Etymology · Languages · Wiktionary", sample: "Word origins", columns: ["Word","Language","Earlier form"], rows: [["wheel","English","hwēol"],["roue","French","rota"],["rueda","Spanish","rota"]], related: "translationum",
    mark: `<path d="M8 24C10 16 15 18 16 12S22 7 24 8" fill="none" stroke="#7d93f0" stroke-width="2.4" stroke-linecap="round"/><circle cx="8" cy="24" r="2.6" fill="#c88626"/><circle cx="24" cy="8" r="2.6" fill="#e7e9ee"/>` },
];

export const HUB = { id: "oss", name: "Open source", line: "by Koray Öner", url: "https://oss.korayoner.dev/", repo: "onerkoray/onerkoray", licence: "MIT · site-kit code", mark: `<path stroke="#8b919a" stroke-width="2" fill="none" d="M9 9H23V23H9Z"/><rect x="5" y="5" width="9" height="9" rx="2" fill="#7d93f0"/><rect x="18" y="18" width="9" height="9" rx="2" fill="#c88626"/><circle cx="23" cy="9" r="3" fill="#e7e9ee"/>` };
export const esc = (s) => String(s).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
export const tile = (mark, attrs = 'aria-hidden="true"') =>
  `<svg viewBox="0 0 32 32" ${attrs}><rect width="32" height="32" rx="7" fill="${TILE}"/>${mark}</svg>`;
export const markOf = (id) => {
  const p = id === HUB.id ? HUB : FAMILY.find((f) => f.id === id);
  if (!p) throw new Error(`kit.json: "id" ${JSON.stringify(id)} is not in the kit's FAMILY list`);
  return p;
};

export function config(dir) {
  const c = JSON.parse(readFileSync(join(dir, "kit.json"), "utf8"));
  for (const k of ["id", "title", "description"]) {
    if (!c[k]) throw new Error(`kit.json: "${k}" is required`);
  }
  const p = markOf(c.id);
  for (const [key, value] of Object.entries({tagline:p.line, name:p.name, url:p.url, repo:p.repo, licence:p.licence})) {
    if (key in c && c[key] !== value) throw new Error("kit.json: " + key + " differs from FAMILY for " + p.id);
    c[key] = value;
  }
  return { lang: "en", brand_href: "./", note: "", ...c, name: c.name ?? p.name, url: c.url ?? p.url, mark: p.mark };
}

// The favicon is the mark on its tile, as a file.
export const faviconSvg = (c) =>
  `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect width="32" height="32" rx="7" fill="${TILE}"/>${c.mark}</svg>\n`;

export function regions(c) {
  const t = (k, fallback) => (c.i18n?.[k] ? ` data-i18n="${c.i18n[k]}"` : fallback ?? "");
  const head = [
    `<meta charset="utf-8">`,
    `<meta name="viewport" content="width=device-width, initial-scale=1">`,
    c.csp ? `<meta http-equiv="Content-Security-Policy" content="${esc(c.csp)}">` : "",
    `<title>${esc(c.title)}</title>`,
    `<meta name="description" content="${esc(c.description)}">`,
    `<meta name="author" content="Koray Öner">`,
    `<link rel="canonical" href="${esc(c.url)}">`,
    `<meta name="color-scheme" content="dark light">`,
    `<meta name="theme-color" content="#0b0d10" media="(prefers-color-scheme: dark)">`,
    `<meta name="theme-color" content="#ffffff" media="(prefers-color-scheme: light)">`,
    `<link rel="icon" href="favicon.ico" sizes="32x32">`,
    `<link rel="icon" href="favicon.svg" type="image/svg+xml">`,
    `<link rel="apple-touch-icon" href="apple-touch-icon.png">`,
    `<meta property="og:type" content="website">`,
    `<meta property="og:site_name" content="korayoner.dev">`,
    `<meta property="og:title" content="${esc(c.og_title ?? c.title)}">`,
    `<meta property="og:description" content="${esc(c.og_description ?? c.description)}">`,
    `<meta property="og:url" content="${esc(c.url)}">`,
    `<meta property="og:image" content="${esc(c.url)}og.png">`,
    `<meta property="og:image:width" content="1200">`,
    `<meta property="og:image:height" content="630">`,
    `<meta property="og:image:alt" content="${esc(`${c.name}: ${c.tagline}`)}">`,
    `<meta name="twitter:card" content="summary_large_image">`,
    `<link rel="preload" href="fonts/inter-latin-wght-normal.woff2" as="font" type="font/woff2" crossorigin>`,
    `<link rel="stylesheet" href="kit.css">`,
  ].filter(Boolean);
  const brand = `<a class="brand kd-brand" href="${esc(c.brand_href)}" aria-label="${esc(c.name)}">${tile(c.mark)}<span>${esc(c.name)}</span><small${t("tagline")}>${esc(c.tagline)}</small></a>`;
  const family = FAMILY.map((f) =>
    `<a href="${f.url}"${f.id === c.id ? ' aria-current="page"' : ""}${f.lang && f.lang !== c.lang ? ` hreflang="${f.lang}"` : ""}>${tile(f.mark)}<b>${esc(f.name)}</b><span>${esc(f.line)}</span></a>`);
  const foot = [
    `<footer class="foot kd-foot">`,
    `<span class="kd-by"><span${t("built_by")}>Built by</span> <a href="https://korayoner.dev/koray-oner/">Koray Öner</a></span>`,
    c.note ? `<span class="kd-grow">${c.note}</span>` : "",
    `<span>${esc(c.licence)}</span>`,
    `<a href="https://github.com/${esc(c.repo)}"${t("source")}>Source</a>`,
    c.id !== HUB.id ? `<a class="kd-directory" href="${HUB.url}">Open source</a>` : "",
    `<details class="kd-family"><summary${t("projects")}>More projects</summary><nav aria-label="Projects on korayoner.dev">`,
    ...family,
    `<a class="kd-home" href="https://korayoner.dev/"><span>korayoner.dev</span></a>`,
    `</nav></details>`,
    `</footer>`,
  ].filter(Boolean);
  return { head: head.join("\n"), brand, foot: foot.join("\n") };
}

function replace(html, name, body, file) {
  const re = new RegExp(`(<!-- kd:${name} -->)[\\s\\S]*?(<!-- /kd:${name} -->)`);
  if (!re.test(html)) throw new Error(`${file}: no <!-- kd:${name} --> … <!-- /kd:${name} --> region`);
  return html.replace(re, (_, a, b) => `${a}\n${body}\n${b}`);
}

export function render(dir) {
  const c = config(dir);
  const r = regions(c);
  const file = join(dir, "index.html");
  let html = readFileSync(file, "utf8");
  html = html.replace(/<html lang="[^"]*"/, `<html lang="${c.lang}"`);
  for (const k of ["head", "brand", "foot"]) html = replace(html, k, r[k], file);
  const css = readFileSync(join(HERE, "kit.css"), "utf8");
  const out = { "index.html": html, "kit.css": css, "favicon.svg": faviconSvg(c) };
  // The same logo for the repository's README (kit.json "logo", relative to DIR).
  if (c.logo) out[c.logo] = faviconSvg(c).replace("<svg ", `<svg role="img" aria-label="${esc(c.name)}" `);
  return out;
}

const REQUIRED = ["favicon.ico", "favicon-96.png", "apple-touch-icon.png", "og.png",
  "fonts/inter-latin-wght-normal.woff2", "fonts/inter-latin-ext-wght-normal.woff2",
  "fonts/jetbrains-mono-latin-wght-normal.woff2", "fonts/jetbrains-mono-latin-ext-wght-normal.woff2"];

function check(dir) {
  const out = render(dir);
  const problems = [];
  for (const [f, want] of Object.entries(out)) {
    const p = join(dir, f);
    if (!existsSync(p)) problems.push(`${f}: missing (run: node kit.mjs stamp ${dir})`);
    else if (readFileSync(p, "utf8") !== want) problems.push(`${f}: differs from the kit (run: node kit.mjs stamp ${dir})`);
  }
  for (const f of REQUIRED) if (!existsSync(join(dir, f))) problems.push(`${f}: missing${f.endsWith(".png") || f.endsWith(".ico") ? ` (run: node kit.mjs icons ${dir})` : ""}`);
  const stamp = join(dir, ".kit-icons");
  if (existsSync(stamp) && readFileSync(stamp, "utf8").trim() !== iconKey(config(dir))) {
    problems.push(`icons were drawn from another mark or tagline (run: node kit.mjs icons ${dir})`);
  }
  return problems;
}

export const iconKey = (c) => createHash("sha256").update(JSON.stringify([KIT_VERSION, c.mark, c.name, c.tagline, c.url])).digest("hex").slice(0, 16);

// og.png: the mark, the name, the tagline and the address, on the dark page colour.
export function ogSvg(c) {
  const wrap = (s, n) => { const w = s.split(" "); const l = [""]; for (const x of w) { if ((l.at(-1) + " " + x).trim().length > n) l.push(x); else l[l.length - 1] = (l.at(-1) + " " + x).trim(); } return l; };
  const lines = wrap(c.tagline, 38).slice(0, 3);
  const host = c.url.replace(/^https:\/\//, "").replace(/\/$/, "");
  return `<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="630" viewBox="0 0 1200 630">
<rect width="1200" height="630" fill="#0b0d10"/>
<rect x="0" y="622" width="1200" height="8" fill="#7d93f0"/><rect x="900" y="622" width="300" height="8" fill="#c88626"/>
<g transform="translate(88 96) scale(4)"><rect width="32" height="32" rx="7" fill="${TILE}"/>${c.mark}</g>
<text x="88" y="330" font-family="Inter" font-weight="600" font-size="84" fill="#e6e8eb" letter-spacing="-1.5">${esc(c.name)}</text>
${lines.map((l, i) => `<text x="88" y="${400 + i * 52}" font-family="Inter" font-weight="400" font-size="40" fill="#8b919a">${esc(l)}</text>`).join("\n")}
<text x="88" y="566" font-family="JetBrains Mono" font-weight="500" font-size="26" fill="#7d93f0">${esc(host)}</text>
<text x="1112" y="566" text-anchor="end" font-family="Inter" font-weight="500" font-size="26" fill="#5d636c">Koray Öner</text>
</svg>`;
}

export function ico(pngs) {
  // ICO with PNG entries (Vista and later read these).
  const head = Buffer.alloc(6 + 16 * pngs.length);
  head.writeUInt16LE(0, 0); head.writeUInt16LE(1, 2); head.writeUInt16LE(pngs.length, 4);
  let off = head.length;
  pngs.forEach(([size, buf], i) => {
    const e = 6 + 16 * i;
    head.writeUInt8(size >= 256 ? 0 : size, e); head.writeUInt8(size >= 256 ? 0 : size, e + 1);
    head.writeUInt16LE(1, e + 4); head.writeUInt16LE(32, e + 6);
    head.writeUInt32LE(buf.length, e + 8); head.writeUInt32LE(off, e + 12);
    off += buf.length;
  });
  return Buffer.concat([head, ...pngs.map(([, b]) => b)]);
}

async function icons(dir) {
  const c = config(dir);
  const { Resvg } = await import(process.env.KIT_RESVG ?? "@resvg/resvg-js");
  const fontFiles = (process.env.KIT_FONTS ?? "").split(":").filter(Boolean);
  const png = (svg, width) => new Resvg(svg, { fitTo: { mode: "width", value: width }, font: { fontFiles, loadSystemFonts: false, defaultFontFamily: "Inter" } }).render().asPng();
  const fav = faviconSvg(c);
  writeFileSync(join(dir, "favicon-96.png"), png(fav, 96));
  // The touch icon is square; the platform rounds it, so draw the tile without corners.
  writeFileSync(join(dir, "apple-touch-icon.png"), png(fav.replace('rx="7"', 'rx="0"'), 180));
  writeFileSync(join(dir, "favicon.ico"), ico([16, 32, 48].map((s) => [s, png(fav, s)])));
  if (!fontFiles.length) throw new Error("og.png needs KIT_FONTS=Inter.ttf:JetBrainsMono.ttf (variable TTFs; see README)");
  writeFileSync(join(dir, "og.png"), png(ogSvg(c), 1200));
  writeFileSync(join(dir, ".kit-icons"), iconKey(c) + "\n");
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [cmd, dir] = process.argv.slice(2);
  try {
    if (!dir || !["stamp", "check", "icons"].includes(cmd)) throw new Error("usage: node kit.mjs stamp|check|icons DIR");
    if (cmd === "stamp") {
      for (const [f, body] of Object.entries(render(dir))) writeFileSync(join(dir, f), body);
      console.log(`stamped ${dir} (kit ${KIT_VERSION})`);
    } else if (cmd === "check") {
      const p = check(dir);
      if (p.length) { console.error(p.map((x) => `kit: ${dir}/${x}`).join("\n")); process.exit(1); }
      console.log(`kit: ${dir} is current (kit ${KIT_VERSION})`);
    } else {
      await icons(dir);
      console.log(`icons drawn for ${dir}`);
    }
  } catch (e) { console.error(`kit: ${e.message}`); process.exit(1); }
}
