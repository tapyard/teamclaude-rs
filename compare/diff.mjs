// Structural comparison of two normalised documents, and the list of differences that were agreed on.

import { readFileSync } from 'node:fs';

const isObj = (v) => v !== null && typeof v === 'object' && !Array.isArray(v);
const approx = (v) => (typeof v === 'string' && /^≈[^ ]+$/.test(v) ? Number(v.slice(1)) : null);
const moment = (v) => { const m = typeof v === 'string' && /^≈(-?\d+) s$/.exec(v); return m ? Number(m[1]) : null; };

/** Differences as { path, kind, left, right }. kind: value | missing (only left has it) | extra (only right) | order. */
export function diff(left, right, path = '', out = []) {
  if (Object.is(left, right)) return out;
  if (moment(left) !== null && moment(right) !== null && Math.abs(moment(left) - moment(right)) <= 60) return out;
  const a = approx(left);
  const b = approx(right);
  if (a !== null || b !== null) {
    const x = a ?? left;
    const y = b ?? right;
    if (typeof x === 'number' && typeof y === 'number' && Math.abs(x - y) <= 0.02 * Math.max(Math.abs(x), Math.abs(y), 1e-9)) return out;
  }
  if (isObj(left) && isObj(right)) {
    const lk = Object.keys(left);
    const rk = Object.keys(right);
    for (const k of lk) {
      if (k in right) diff(left[k], right[k], `${path}/${k}`, out);
      else out.push({ path: `${path}/${k}`, kind: 'missing', left: left[k] });
    }
    for (const k of rk) if (!(k in left)) out.push({ path: `${path}/${k}`, kind: 'extra', right: right[k] });
    const common = lk.filter((k) => k in right);
    const other = rk.filter((k) => k in left);
    if (common.some((k, i) => k !== other[i])) out.push({ path, kind: 'order', left: common.join(','), right: other.join(',') });
    return out;
  }
  if (Array.isArray(left) && Array.isArray(right)) {
    if (left.length === right.length) { left.forEach((v, i) => diff(v, right[i], `${path}/${i}`, out)); return out; }
    return diffLists(left, right, path, out);
  }
  out.push({ path, kind: 'value', left, right });
  return out;
}

/** Lists of different length: align them by their longest common subsequence, so that one missing line is one difference. */
function diffLists(left, right, path, out) {
  const l = left.map((v) => JSON.stringify(v));
  const r = right.map((v) => JSON.stringify(v));
  const n = l.length;
  const m = r.length;
  if (n * m > 4e6) { out.push({ path, kind: 'value', left: `${n} entries`, right: `${m} entries` }); return out; }
  const t = Array.from({ length: n + 1 }, () => new Uint32Array(m + 1));
  for (let i = n - 1; i >= 0; i--) for (let j = m - 1; j >= 0; j--) t[i][j] = l[i] === r[j] ? t[i + 1][j + 1] + 1 : Math.max(t[i + 1][j], t[i][j + 1]);
  let i = 0;
  let j = 0;
  while (i < n || j < m) {
    if (i < n && j < m && l[i] === r[j]) { i++; j++; continue; }
    if (j < m && (i === n || t[i][j + 1] >= t[i + 1][j])) { out.push({ path: `${path}/+${j}`, kind: 'extra', right: right[j] }); j++; } else { out.push({ path: `${path}/${i}`, kind: 'missing', left: left[i] }); i++; }
  }
  return out;
}

const globs = new Map();
export function glob(pattern, text) {
  let re = globs.get(pattern);
  if (!re) {
    re = new RegExp(`^${pattern.replace(/[.+^${}()|[\]\\]/g, '\\$&').replace(/\*\*|\*|\?/g, (g) => (g === '**' ? '.*' : g === '*' ? '[^/]*' : '.'))}$`);
    globs.set(pattern, re);
  }
  return re.test(text);
}

/** Scenario names: `*` crosses the slash, so that `429*` and `*refresh*` do what they look like. */
export const named = (pattern, name) => glob(pattern.trim().replace(/\*+/g, '**'), name);

const shown = (v) => (typeof v === 'string' ? v : JSON.stringify(v) ?? '');

/** The value `diff` would name `path` in `doc`. Keys may hold slashes themselves. */
function at(doc, path) {
  if (!path) return doc;
  if (doc === null || typeof doc !== 'object') return undefined;
  for (const k of Object.keys(doc)) {
    if (path !== `/${k}` && !path.startsWith(`/${k}/`)) continue;
    const found = at(doc[k], path.slice(k.length + 1));
    if (found !== undefined) return found;
  }
  return undefined;
}

const FIELDS = ['row', 'scenario', 'path', 'kind', 'node', 'rust', 'where', 'count', 'note', 'used'];

/** compare/allowed.json against docs/differences.md. */
export class Allowed {
  constructor(file, differences) {
    this.entries = JSON.parse(readFileSync(file, 'utf8')).map((e) => ({ ...e, used: 0 }));
    let rows = [];
    try {
      rows = readFileSync(differences, 'utf8').split('\n').filter((l) => /^\s*\|/.test(l) && !/^\s*\|\s*-/.test(l)).map((l) => l.split('|')[1].trim());
    } catch { /* reported below: every entry lacks its row */ }
    this.problems = [];
    for (const [i, e] of this.entries.entries()) {
      const id = `allowed.json entry ${i + 1}`;
      if (!e.row || !rows.includes(e.row)) this.problems.push(`${id}: docs/differences.md has no row whose first column is ${JSON.stringify(e.row ?? null)}`);
      if (!e.path) this.problems.push(`${id}: no path`);
      for (const k of Object.keys(e)) if (!FIELDS.includes(k)) this.problems.push(`${id}: unknown field "${k}"`);
      // Such an entry would pass whatever the port did there.
      if (!e.node && !e.rust && !e.where && !e.note) this.problems.push(`${id}: it pins neither side ("node", "rust", "where"); a "note" has to say why`);
    }
  }

  /** The differences of one scenario, split into { allowed, rest }. `docs`: the two records they come from. */
  split(scenario, differences, docs) {
    const spent = new Map();
    const allowed = [];
    const rest = [];
    for (const d of differences) (this.#covers(scenario, d, docs, spent) ? allowed : rest).push(d);
    return { allowed, rest };
  }

  #covers(scenario, d, docs, spent) {
    for (const e of this.entries) {
      if (e.scenario && !e.scenario.split(',').some((g) => named(g, scenario))) continue;
      if (!e.path || !glob(e.path, d.path)) continue;
      if (e.kind && e.kind !== d.kind) continue;
      if (e.node && !new RegExp(e.node, 's').test(shown(d.left))) continue;
      if (e.rust && !new RegExp(e.rust, 's').test(shown(d.right))) continue;
      if (Object.entries(e.where ?? {}).some(([path, re]) => !new RegExp(re, 's').test(shown(at(docs[1], path))))) continue;
      if (e.count && (spent.get(e) ?? 0) >= e.count) continue;
      spent.set(e, (spent.get(e) ?? 0) + 1);
      e.used += 1;
      return true;
    }
    return false;
  }

  unused() { return this.entries.filter((e) => !e.used); }
}
