// Makes two runs of one scenario comparable. Only what no two runs can share is replaced, and by a token which says what the value was:
//
//   <T:+2h>      a moment the scenario itself chose (quota reset, token expiry)
//   <now@1>      the clock during phase 1; a phase starts with each start of the server, or where the scenario says so
//   <now@1+30s>  a moment 30 s after something that happened in phase 1
//   <uuid#2>     the second distinct UUID of the document; the same UUID gets the same token everywhere
//
// so equality is kept for identifiers and chosen moments, and order is kept between phases. README.md lists the rules for the reader;
// RULES below is what `run.mjs --rules` prints.

export const RULES = [
  ['time', 'epoch milliseconds, epoch seconds and ISO dates near the present → <T:…> / <now@phase±duration>'],
  ['uuid', 'UUIDs, except those the scenarios write themselves (they start with 00000000-, aaaaaaaa- or bbbbbbbb-) and the OAuth client id → <uuid#n>'],
  ['secret', 'generated keys (tc-…), OAuth state and PKCE values, WebSocket keys → <key#n>, <state#n>, …'],
  ['pid', 'process ids → <pid>'],
  ['duration', 'measured durations (durationMs, uptimeSeconds, "(0.1s)" in log lines, "in 12ms", "lag=812ms") → <duration>'],
  ['eventLoop', 'the measurements of server.eventLoop → <measured>; the keys stay'],
  ['countdown', 'seconds until a moment (Retry-After, retry_after_seconds, "in 58s") → <until T:+2h> or ~60s; values up to 15 stay'],
  ['float', 'figures derived from the clock (pressure, forecast rates) → compared with 2% tolerance'],
  ['forecast', 'moments the fleet forecast works out → seconds from the start, compared with a tolerance of a minute; in the text of status → <forecast>'],
  ['learned', 'the tolerated concurrency (concCap) in scenarios with parallel requests → <learned>'],
  ['slot', '15-minute usage slots and hour buckets → relative to the start of the run; the per-minute counts of affinity.routed → one per account'],
  ['header', 'Date, and Content-Length (checked against the body instead) are dropped; header names are lower-cased and sorted'],
  ['keep-alive', '"Connection: keep-alive" is dropped in both directions: it is the default of HTTP/1.1'],
  ['tmp', 'random parts of temporary file names → <tmp>'],
  ['name', 'the sample only: its name in sentences → the new name of the program (TeamClaude → TeamRouter, `teamclaude login` → `teamrouter login`); see `renamed`'],
];

import { createHash } from 'node:crypto';
import { hostname } from 'node:os';

const DAY = 86_400_000;
const HOST = hostname(); // credentials stored on callback.net name the machine
const UNITS = { s: 1000, m: 60_000, h: 3_600_000, d: DAY };

/** '2h' → ms. */
export function duration(text) {
  const m = /^([+-]?)(\d+(?:\.\d+)?)([smhd])$/.exec(text);
  if (!m) throw new Error(`bad duration ${text}`);
  return (m[1] === '-' ? -1 : 1) * Number(m[2]) * UNITS[m[3]];
}

// Durations the program itself adds to the clock: cooldowns, holds, token lifetimes, intervals. Far enough apart for a scenario of a
// few seconds to tell them apart.
const NICE = ['30s', '60s', '2m', '5m', '10m', '15m', '20m', '30m', '1h', '3h', '5h', '6h', '8h', '12h', '1d', '2d', '3d', '5d', '7d', '10d', '14d', '28d', '30d', '90d', '365d']
  .map((t) => [t, duration(t)]);

/** Paths whose number depends on the exact moment of the measurement. */
const CLOCK_FLOATS = /^(pressure|ratePerDay|placementPressure|ratePerHour|ratePerMs|burnRate|burnRatePerHour|reserve|projected|demand|capacityPerHour|load|score|elapsedFraction|coverage|spanMs|hours|remainingHours|rate|expected)$/;
const DURATIONS = /^(durationMs|uptimeSeconds|elapsedMs|waitedMs|ms)$/;
const SECONDS_UNTIL = /^(retry_after_seconds|retry-after)$/i;

const COMMANDS = 'server|version|help|alias|service|deploy|update|run|env|import|login|status|attach|local|accounts|api|client|switch|statusline|stop-hook|remove|priority|rename|disable|enable|cordon|uncordon|ends|release|route|routes|routing|probe|warmup|threshold|distribute|expiry|callback';
/** Error codes which begin like a variable: part of the interface, the same in both. */
const CODES = 'ROUTING_FAILED|HEADERS_TIMEOUT|BODY_TIMEOUT|UPSTREAM_OVERLOADED|CLIENT_GONE';

/**
 * The port is TeamRouter since 0.2.0, the sample still TeamClaude. One sentence of the sample as the port has to say it.
 *
 * Only the name as a word is replaced. What the name is a part of stays, so that a difference there is reported: routes
 * (`/teamclaude/…`), headers (`x-teamclaude-…`), files (`teamclaude.json`), units, packages, error codes, and a value that is nothing
 * but the name (`serverInfo.name`, a realm).
 */
export function renamedText(s) {
  return s
    .replace(/(?<=\x1b\[\d*m)TeamClaude|(?<![\w/@.-])TeamClaude(?![\w/-]| 1\.\d)/g, 'TeamRouter')
    .replace(new RegExp(`(?<![\\w/@.:=-])teamclaude (?=(?:${COMMANDS})(?![\\w=]))`, 'g'), 'teamrouter ')
    .replace(new RegExp(`\\bTEAMCLAUDE_(?!(?:${CODES})\\b)(?=[A-Z*])`, 'g'), 'TEAMROUTER_')
    // The rest of a sentence: "blocked by teamclaude (", "something other than teamclaude is", "teamclaude 1/3 work".
    .replace(/(?<=^|[\s;\]])teamclaude(?=[:,]? [\w("[]|,$)/g, (word, at, all) => (/(?:systemctl .*|--transport http |realm=)$/.test(all.slice(0, at)) ? word : 'teamrouter'));
}

/**
 * The record of the sample in the port's words: what it prints, logs and answers, never a key of a JSON document, a header, what a
 * provider or another program was sent, or the name of a file.
 *
 * `by(kind, name)` says whether the sample made a step or a log: in the scenarios where the two take turns it does so in both
 * records. `fresh`: the scenario starts without a config (its option of that name), and the port gives the one it makes the new name:
 * `teamclaude.json` and the state beside it then read `teamrouter…` in the sample's record, everything in them being compared.
 */
export function renamed(doc, by, fresh = false) {
  const sentences = (v) => (typeof v === 'string' ? renamedText(v) : Array.isArray(v) ? v.map(sentences) : v && typeof v === 'object' ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, k === 'headers' ? x : sentences(x)])) : v);
  const steps = Object.fromEntries(Object.entries(doc.steps).map(([name, step]) => [name, by('step', name) ? sentences(step) : step]));
  // A file may have lines of both.
  const files = Object.fromEntries(Object.entries(doc.files).map(([name, file]) => [name, /\.(log|json)$/.test(name) ? sentences(file) : file]));
  const out = { ...doc, steps, log: doc.log.map((lines, i) => (by('log', i) ? sentences(lines) : lines)), files };
  return fresh && by('side') ? JSON.parse(JSON.stringify(out).replace(/\.config\/teamclaude(?=(?:\.state)?\.json)/g, '.config/teamrouter')) : out;
}

export class Normalizer {
  /**
   * @param {{ phases: {start: number, end: number}[], anchors: Map<number, string>, start: number }} clock
   * @param {{ parallel?: boolean }} options  requests ran side by side: how many at once is not the same in two runs
   */
  constructor(clock, { parallel = false } = {}) {
    this.clock = clock;
    this.parallel = parallel;
    this.ids = new Map();
    this.counts = {};
    this.fired = new Set();
  }

  #token(kind, value) {
    const key = `${kind}:${value}`;
    let t = this.ids.get(key);
    if (!t) {
      this.counts[kind] = (this.counts[kind] ?? 0) + 1;
      t = `<${kind}#${this.counts[kind]}>`;
      this.ids.set(key, t);
    }
    this.fired.add(kind === 'uuid' ? 'uuid' : 'secret');
    return t;
  }

  /** A PKCE verifier is named after the challenge it belongs to, so that a wrong one shows. */
  #verifier(v) {
    return this.#token('pkce', createHash('sha256').update(v).digest('base64url')).replace('<', '<verifier of ');
  }

  /** The token for a moment, or null when it is nowhere near the run. `slack`: how far below the true moment the value may be. */
  time(ms, slack = 0) {
    const { phases, anchors, start } = this.clock;
    if (Math.abs(ms - start) > 800 * DAY) return null;
    this.fired.add('time');
    for (const [at, name] of anchors) if (at >= ms && at <= ms + slack) return `<T:${name}>`;
    if (!slack && ms % 60_000 === 0) return null; // a boundary of the calendar (a week, a schedule), not something measured
    const phase = (v) => phases.findIndex((p) => v + slack >= p.start - 1 && v <= p.end + 1);
    const p = phase(ms);
    if (p >= 0) return `<now@${p}>`;
    const last = phases.findIndex((x) => ms > x.end && ms <= x.end + 16_000);
    if (last >= 0) return `<now@${last}+a few seconds>`;
    for (const [name, d] of NICE) {
      const after = phase(ms - d);
      if (after >= 0) return `<now@${after}+${name}>`;
      const before = phase(ms + d);
      if (before >= 0) return `<now@${before}-${name}>`;
    }
    // The start of a quota window whose end the scenario chose.
    for (const name of ['5h', '7d']) for (const [at, anchor] of anchors) if (at - duration(name) === ms) return `<T:${anchor}-${name}>`;
    return null; // a date with no tie to this run (a week or billing boundary, an example in a text) reads the same in both
  }

  /** Seconds counted down from the moment an answer was made (between `from` and `to`). */
  countdown(n, from, to) {
    if (!(n > 15)) return n;
    this.fired.add('countdown');
    for (const [at, name] of this.clock.anchors) if (at >= from + (n - 1) * 1000 - 1000 && at <= to + n * 1000 + 1000) return `<until T:${name}>`;
    for (const [name, d] of NICE) if (n * 1000 <= d && n * 1000 > d - (to - this.clock.start) - 2000) return `<~${name}>`;
    return n;
  }

  text(s) {
    if (typeof s !== 'string' || !s) return s;
    let out = s.replaceAll(HOST, '<host>');
    out = out.replace(/\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi, (u) => (/^(00000000|aaaaaaaa|bbbbbbbb|9d1c250a)-/.test(u) ? u : this.#token('uuid', u.toLowerCase())));
    out = out.replace(/\btc-[A-Za-z0-9_-]{32,43}(?![A-Za-z0-9_-])/g, (k) => this.#token('key', k));
    out = out.replace(/\btc-[A-Za-z0-9_-]{2}…[A-Za-z0-9_-]{4}/g, () => { this.fired.add('secret'); return '<masked key>'; });
    out = out.replace(/([?&](?:amp;)?(?:state|code_challenge)=)([A-Za-z0-9_-]{20,})/g, (_, k, v) => k + this.#token(k.includes('state') ? 'state' : 'pkce', v));
    out = out.replace(/\bcode_verifier=([A-Za-z0-9_-]{43,128})/g, (_, v) => `code_verifier=${this.#verifier(v)}`);
    out = out.replace(/(localhost(?:%3A|:))\d{5}((?:%2F|\/)callback)/g, '$1<port>$2');
    out = out.replace(/\b(Mon|Tue|Wed|Thu|Fri|Sat|Sun), \d\d [A-Z][a-z]{2} 20[23]\d \d\d:\d\d:\d\d GMT/g, '<http date>');
    out = out.replace(/\b\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.(\d+))?(Z|[+-]\d\d:\d\d)/g, (d, frac) => this.time(Date.parse(d), frac ? 0 : 999)?.replace('<', `<iso${frac ? '' : 's'} `) ?? d);
    out = out.replace(/(?<![\w.-])(1[6-9]\d{11}|2[0-2]\d{11})(?![\w-]|\.\d)/g, (d) => this.time(Number(d)) ?? d);
    out = out.replace(/(?<![\w.-])(1[6-9]\d{8}|2[0-2]\d{8})(?![\w-]|\.\d)/g, (d) => this.time(Number(d) * 1000, 999)?.replace('<', '<sec ') ?? d);
    out = out.replace(/\((?:pid )(\d+)\)|\bpid (\d+)\b/g, (m) => { this.fired.add('pid'); return m.replace(/\d+/, '<pid>'); });
    out = out.replace(/(\(|, )\d+\.\ds\)/g, (_, a) => { this.fired.add('duration'); return `${a}<duration>)`; });
    out = out.replace(/(\bin |, |\blag=|another process after )\d+ms\b/g, (_, a) => { this.fired.add('duration'); return `${a}<duration>`; });
    out = out.replace(/\b((?:retry |resets? |again |back )?in|waiting|retry-after|throttling|rotation for) (\d+)s\b/g, (m, w, n) => { const v = this.countdown(Number(n), this.clock.start, this.clock.start); return v === Number(n) ? m : `${w} ${v}`; });
    out = out.replace(/(all accounts out in ~?|first back )\d+[smhd](?:\d+[mh])?/g, (_, a) => { this.fired.add('forecast'); return `${a}<forecast>`; });
    // The status text: "up 1s", "last 0s ago", "throttle 59m", "retry in 14m".
    out = out.replace(/\bup \d+s\b|\b\d+s ago\b/g, (m) => { this.fired.add('duration'); return m.replace(/\d+s/, '<seconds>'); });
    out = out.replace(/\b(throttle|cooldown|retry in|re-check in|next|until|expires|\(in) (\d+)([smhd])(?:(\d+)([smh]))?/g, (m, w, n, u, n2, u2) => {
      const ms = Number(n) * UNITS[u] + (n2 ? Number(n2) * UNITS[u2] : 0);
      const unit = u2 ?? u;
      for (const [name, d] of NICE) if (d >= ms && d - ms <= UNITS[unit === 's' ? 'm' : unit] && d - ms <= Math.max(20_000, 60_000 * (unit === 's' ? 0 : 1))) { this.fired.add('countdown'); return `${w} ~${name}`; }
      return m;
    });
    out = out.replace(/\bimage-\d{4}-\d\d-\d\dT[\d-]+Z-[0-9a-f]{8}\b/g, 'image-<stamp>');
    out = out.replace(/\.tmp-\d+-[0-9a-f]+/g, () => { this.fired.add('tmp'); return '.tmp-<tmp>'; });
    return out;
  }

  value(v, key = '') {
    const outer = this.forecast;
    if (/^(fleetForecast|fleetTimeline|forecast)$/.test(key)) this.forecast = true;
    try { return this.#value(v, key); } finally { this.forecast = outer; }
  }

  /** Affinity counts what it routed by account and minute, and a run may cross the end of a minute: one entry per account. */
  #routed(entries) {
    const sums = new Map();
    for (const e of entries) {
      const k = JSON.stringify(e?.account);
      if (sums.has(k)) sums.get(k).count += e.count; else sums.set(k, { ...e });
    }
    return [...sums.values()];
  }

  #value(v, key) {
    if (v === null || v === undefined || typeof v === 'boolean') return v ?? null;
    if (typeof v === 'number') {
      if (key === 'pid') { this.fired.add('pid'); return '<pid>'; }
      if (DURATIONS.test(key)) { this.fired.add('duration'); return '<duration>'; }
      if (key === 'since' && v % 3_600_000 === 0) { this.fired.add('slot'); return `<hour${v / 3_600_000 - Math.floor(this.clock.start / 3_600_000)}>`; }
      if (Number.isInteger(v) && v > 1.6e12 && v < 2.3e12) {
        const known = this.time(v);
        if (known || !this.forecast) return known ?? v;
        this.fired.add('forecast');
        return `≈${Math.round((v - this.clock.start) / 1000)} s`;
      }
      if (Number.isInteger(v) && v > 1.6e9 && v < 2.3e9) return this.time(v * 1000, 999)?.replace('<', '<sec ') ?? v;
      if (v > 1.6e12 && v < 2.3e12) return this.time(v, 1) ?? v;
      if (key === 'concCap' && this.parallel) { this.fired.add('learned'); return '<learned>'; }
      if (CLOCK_FLOATS.test(key) && !Number.isInteger(v)) { this.fired.add('float'); return `≈${v.toPrecision(6)}`; }
      if (key === 'hour' && v > 400_000 && v < 700_000) { this.fired.add('slot'); return `<hour${v - Math.floor(this.clock.start / 3_600_000) || ''}>`; }
      if (key === 'minute' && v > 26_000_000) { this.fired.add('slot'); return '<minute>'; }
      return v;
    }
    if (typeof v === 'string') {
      if (key === 'code_verifier') return this.#verifier(v);
      if (key === 'state' && /^[A-Za-z0-9_-]{43}$/.test(v)) return this.#token('state', v);
      // JSON inside a string (tool results, api-call bodies) is compared as JSON.
      if (v.length > 1 && /^[[{]/.test(v)) {
        let inner;
        try { inner = JSON.parse(v); } catch { return this.text(v); }
        return { 'JSON in a string': this.value(inner), ...(JSON.stringify(inner) === v ? {} : { 'not compact': true }) };
      }
      return this.text(v);
    }
    if (Array.isArray(v)) return (key === 'routed' ? this.#routed(v) : v).map((x) => this.value(x, key));
    if (key === 'eventLoop') { this.fired.add('eventLoop'); return Object.fromEntries(Object.keys(v).map((k) => [k, k === 'warnLagMs' ? v[k] : '<measured>'])); }
    const out = {};
    for (const [k, x] of Object.entries(v)) {
      let name = this.text(k);
      if (key === 'slots' && /^\d{7}$/.test(k)) { this.fired.add('slot'); name = `<slot${Number(k) - Math.floor(this.clock.start / 900_000) || ''}>`; }
      if (SECONDS_UNTIL.test(k) && /^\d+$/.test(String(x))) { const c = this.countdown(Number(x), this.clock.start, this.clock.phases.at(-1).end); out[name] = c === Number(x) ? x : c; continue; }
      out[name] = this.value(x, k);
    }
    return out;
  }
}
