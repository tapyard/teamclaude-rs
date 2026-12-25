// Records what the sample's own tests do with an AccountManager, for the Rust port to repeat.
//
//   cd tmp/node && TC_RECORD=out.jsonl node --import <this file> test/route-pin.test.js
//
// Every call that a test makes on a manager (or on the trackers and learners it holds) is written down with its
// arguments, its result, the lines it printed and what it changed. What a test writes into the manager by hand between
// two calls shows as a difference of states and becomes an operation of its own. Calls the manager makes on itself are
// not written: they are the decision under test. The source files of the sample stay untouched; they are wrapped as
// they are loaded. record-all.mjs runs the files and packs the result.

import { appendFileSync, writeFileSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { delta, spendOf, stateOf } from './state.mjs';

const target = process.env.TC_RECORD ?? 'record.jsonl';
writeFileSync(target, '');

const PARTS = { sessionTracker: 'SessionTracker', sessionPins: 'SessionPins', burnRateLearner: 'BurnRateLearner', concurrencyLearner: 'ConcurrencyLearner', outsideSpend: 'OutsideSpendTracker', quotaSeries: 'QuotaSeries' };

const PURE = { 'status-renderer': ['renderStatus', 'unavailableLine'], oauth: ['normalizeUsagePayload', 'normalizeSpend'], 'codex-usage': ['normalizeCodexUsagePayload'] };

/** @typedef {{ line: number, title: string, lines: any[], flags: Set<string> }} Case */
/** @type {Case|null} */
let current = null;
let depth = 0;
let made = 0;
/** @type {Map<any, { id: number, state: Record<string, any>, owner: Case, series: any, tracker: any, clock: (() => number)|null }>} */
const managers = new Map();

const real = Date;
// Without a clock of its own a test sees one that stands still, so that a run is the same every time.
const FROZEN = real.UTC(2026, 10, 2, 12);
// A tracker with a clock of its own lends it to the manager: Rust has one clock for both.
/** @type {(() => number)|null} */
let lent = null;
globalThis.Date = class extends real {
  constructor(/** @type {any[]} */ ...args) { if (args.length) super(.../** @type {[any]} */ (args)); else super(lent ? lent() : FROZEN); }
  static now() { return lent ? lent() : FROZEN; }
};

function encode(/** @type {any} */ am, /** @type {any} */ v, /** @type {(why: string) => void} */ flag) {
  if (v === undefined || v === null) return null;
  if (typeof v === 'function') { flag('function argument'); return null; }
  if (typeof v === 'number' && !Number.isFinite(v)) return { $number: String(v) };
  if (typeof v !== 'object') return v;
  if ('quota' in v && 'credential' in v) {
    if (am.accounts[v.index] === v) return { $account: v.index };
    flag('an account outside the pool');
    return { $account: null };
  }
  if (v instanceof Set) return { $set: [...v].map(x => encode(am, x, flag)) };
  if (v instanceof Map) return { $map: [...v].map(([k, x]) => [k, encode(am, x, flag)]) };
  if (typeof v.then === 'function') { flag('asynchronous'); return null; }
  if (v instanceof Date) return v.toJSON();
  if (Array.isArray(v)) return v.map(x => encode(am, x, flag));
  if (Object.getPrototypeOf(v) !== Object.prototype && Object.getPrototypeOf(v) !== null) { flag(`argument of ${v.constructor?.name}`); return null; }
  return Object.fromEntries(Object.entries(JSON.parse(JSON.stringify(v))).filter(([k]) => k !== 'armedAt').map(([k]) => [k, encode(am, k === 'spend' ? spendOf(v[k]) : v[k], flag)]));
}

const quietly = (/** @type {() => any} */ f) => { depth++; try { return f(); } finally { depth--; } };

/** Runs `f` and returns its result with the lines it printed. */
function listening(/** @type {() => any} */ f) {
  /** @type {string[]} */
  const log = [];
  const kinds = /** @type {const} */ (['log', 'warn', 'error']);
  const before = kinds.map(k => console[k]);
  kinds.forEach((k, i) => { console[k] = (...args) => { log.push(args.join(' ')); before[i].apply(console, args); }; });
  try { return { out: f(), log }; } finally { kinds.forEach((k, i) => { console[k] = before[i]; }); }
}

/** @param {any} am */
function known(am) {
  const m = managers.get(am);
  if (!m || !current) return null;
  for (const [what, part] of [['manager', am], ...Object.keys(PARTS).map(k => [k, am[k]])]) {
    for (const [name, value] of Object.entries(part)) if (typeof value === 'function' && (name in Object.getPrototypeOf(part))) current.flags.add(`${what}.${name} replaced by the test`);
  }
  if (m.owner !== current) current.flags.add('a manager of another case');
  return m;
}

/** Whatever the test changed by hand since the last operation. */
function drift(/** @type {any} */ am, /** @type {any} */ m) {
  if (m.clock) lent = m.clock;
  const state = quietly(() => stateOf(am));
  if (am.quotaSeries !== m.series) {
    current?.lines.push({ op: 'series', m: m.id, now: Date.now(), series: quietly(() => am.quotaSeries.toJSON()), state: {} });
    m.series = am.quotaSeries;
  }
  if (am.sessionTracker !== m.tracker) current?.flags.add('another tracker');
  const changed = delta(m.state, state);
  if (Object.keys(changed).length) current?.lines.push({ op: 'set', m: m.id, now: Date.now(), state: changed });
  m.state = state;
}

globalThis.__record = {
  enter(/** @type {any[]} */ args) { depth++; return args; },
  leave() { depth--; },
  created(/** @type {any} */ am, /** @type {any[]} */ [accounts, threshold, options = {}], /** @type {string[]} */ log) {
    if (depth > 0) return;
    const c = current;
    if (!c) return;
    const clock = options.sessionTracker?._now;
    const own = clock && String(clock) !== '() => Date.now()' ? clock : null;
    if (own) lent = own;
    const state = quietly(() => stateOf(am));
    const id = made++;
    managers.set(am, { id, state, owner: c, series: am.quotaSeries, tracker: am.sessionTracker, clock: own });
    const flag = (/** @type {string} */ why) => c.flags.add(why);
    if (JSON.stringify(encode(am, [accounts, threshold], flag)).includes('$number')) flag('a number that JSON has no word for');
    const { refreshFn, codexRefreshFn, refreshCoordinator, sessionTracker, ...rest } = options;
    if (sessionTracker?.sessions.size) flag('a tracker that is not empty');
    c.lines.push({ op: 'new', m: id, now: Date.now(), accounts: encode(am, accounts, flag), threshold: encode(am, threshold, flag),
      options: { ...encode(am, rest, flag), ...(sessionTracker ? { ttls: [sessionTracker.knownTtlMs, sessionTracker.activeTtlMs] } : {}) }, log, state: delta({}, state) });
  },
  listening,
  wrap(/** @type {any} */ cls, /** @type {string|null} */ part) {
    for (const name of Object.getOwnPropertyNames(cls.prototype)) {
      const d = /** @type {PropertyDescriptor} */ (Object.getOwnPropertyDescriptor(cls.prototype, name));
      if (name === 'constructor' || typeof d.value !== 'function') continue;
      const original = d.value;
      cls.prototype[name] = function (/** @type {any[]} */ ...args) {
        const am = depth > 0 ? null : part ? [...managers.keys()].find(a => a[part] === this) : this;
        const m = am && known(am);
        if (!m || !current) return original.apply(this, args);
        const c = current;
        const flag = (/** @type {string} */ why) => c.flags.add(`${name}: ${why}`);
        drift(am, m);
        const line = { op: 'call', m: m.id, now: Date.now(), ...(part ? { on: part } : {}), fn: name, args: args.map(a => encode(am, a, flag)) };
        let result;
        try {
          result = listening(() => quietly(() => original.apply(this, args)));
        } catch (error) {
          flag('throws');
          throw error;
        }
        const state = quietly(() => stateOf(am));
        // What goes out as JSON is compared as JSON.
        const out = encode(am, name === 'getStatus' ? JSON.parse(JSON.stringify(result.out)) : result.out, flag);
        c.lines.push({ ...line, out, log: result.log, state: delta(m.state, state) });
        m.state = state;
        return result.out;
      };
    }
  },
  /** A function without a manager that the tests call on what goes in or out: the readers of usage, the status renderer. */
  pure(/** @type {string} */ name, /** @type {(...args: any[]) => any} */ original) {
    return (/** @type {any[]} */ ...args) => {
      const out = original(...args);
      if (depth === 0 && current && args[0] && !/\/src\//.test((new Error().stack ?? '').split('\n')[2])) {
        const plain = name === 'unavailableLine' ? { color: (args[1]?.red?.('x') ?? 'x') !== 'x' } : args[1];
        const now = (typeof plain === 'number' ? plain : plain?.now) ?? Date.now();
        current.lines.push({ op: 'pure', now: Date.now(), fn: name, args: [JSON.parse(JSON.stringify(args[0])), { color: plain?.color === true, now }],
          out: JSON.parse(JSON.stringify(name === 'normalizeSpend' ? spendOf(out) ?? null : out ?? null)) });
      }
      return out;
    };
  },
  test(/** @type {any} */ original) {
    const wrapped = (/** @type {any[]} */ ...args) => {
      const at = /test\/[\w.-]+\.test\.js:(\d+):/.exec(new Error().stack ?? '');
      const fn = args.findIndex(a => typeof a === 'function');
      if (fn >= 0) {
        const body = args[fn];
        /** @type {Case} */
        const mine = { line: Number(at?.[1] ?? 0), title: typeof args[0] === 'string' ? args[0] : body.name, lines: [], flags: new Set() };
        const run = async (/** @type {any} */ self, /** @type {any} */ t) => {
          const outer = current;
          current = mine;
          if (t?.test && !t.test.wrapped) { t.test = globalThis.__record.test(t.test.bind(t)); }
          try {
            await body.call(self, t);
          } catch (error) {
            // Such as a request over a real socket, whose time stands still here.
            mine.flags.add('failed');
            throw error;
          } finally {
            for (const [am, m] of managers) if (m.owner === mine) { drift(am, m); managers.delete(am); }
            current = outer;
            if (!outer) lent = null;
          }
          appendFileSync(target, `${JSON.stringify({ line: mine.line, title: mine.title, flags: [...mine.flags], lines: mine.lines })}\n`);
        };
        args[fn] = body.length > 1 ? body : function (/** @type {any} */ t) { return run(this, t); };
      }
      return original(...args);
    };
    for (const key of ['skip', 'todo', 'only']) if (original[key]) wrapped[key] = original[key];
    wrapped.wrapped = true;
    return wrapped;
  },
};

registerHooks({
  resolve(specifier, context, next) {
    if (specifier === 'node:test' && context.parentURL?.endsWith('.test.js')) return { url: 'record:test', shortCircuit: true };
    return next(specifier, context);
  },
  load(url, context, next) {
    if (url === 'record:test') {
      return { format: 'module', shortCircuit: true, source: `
        import real from 'node:test';
        export * from 'node:test';
        export const test = globalThis.__record.test(real);
        export const it = globalThis.__record.test(real.it);
        export default test;` };
    }
    const loaded = next(url, context);
    const file = /\/src\/([\w-]+)\.js(\?|$)/.exec(url)?.[1];
    let source = loaded.source?.toString();
    if (file === 'account-manager') {
      source = source.replace('export class AccountManager {', 'class AccountManagerBase {') + `
        globalThis.__record.wrap(AccountManagerBase, null);
        export class AccountManager extends AccountManagerBase {
          constructor(...args) {
            const said = globalThis.__record.said = [];
            const { log, warn, error } = console;
            const tee = f => (...a) => { said.push(a.join(' ')); f.apply(console, a); };
            Object.assign(console, { log: tee(log), warn: tee(warn), error: tee(error) });
            super(...globalThis.__record.enter(args));
            Object.assign(console, { log, warn, error });
            globalThis.__record.leave();
            globalThis.__record.created(this, args, said);
          }
        }`;
    }
    for (const name of PURE[/** @type {keyof typeof PURE} */ (file)] ?? []) {
      source = source.replace(`export function ${name}(`, `function ${name}Plain(`) + `\nexport const ${name} = globalThis.__record.pure('${name}', ${name}Plain);`;
    }
    for (const [part, name] of Object.entries(PARTS)) {
      if (source?.includes(`export class ${name} `) && file !== 'account-manager') source += `\nglobalThis.__record.wrap(${name}, ${JSON.stringify(part)});`;
    }
    return { ...loaded, source };
  },
});
