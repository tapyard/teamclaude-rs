// Seeded random pools and what happens to them. The choices look at the sample's state (which window ends next, who
// serves), so that a short trace gets to the places where decisions are made; what is written down is only the
// operation itself.

const SECOND = 1000;
const MINUTE = 60 * SECOND;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

const MODELS = ['claude-opus-4-8', 'claude-opus-4-8', 'claude-sonnet-5', 'claude-fable-5', 'claude-fable-5', 'claude-haiku-4-5'];
const CODEX_MODELS = ['gpt-5.1-codex', 'gpt-5.1-codex-mini'];
const OWNED = 'glm-5';
const LOCAL = 'local-gpt-oss';
const BUCKET_THRESHOLDS = ['default', 'unified5h', 'unified7d', 'unified7dFable', 'unified7dSonnet', 'tokens', 'requests'];

/** mulberry32: small, seeded and the same everywhere. */
export function random(/** @type {number} */ seed) {
  let a = seed >>> 0;
  const next = () => {
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  const int = (/** @type {number} */ n) => Math.floor(next() * n);
  return {
    next,
    int,
    chance: (/** @type {number} */ p) => next() < p,
    /** @template T @param {T[]} list @returns {T} */
    pick: list => list[int(list.length)],
    between: (/** @type {number} */ lo, /** @type {number} */ hi) => lo + next() * (hi - lo),
  };
}

export function generator(/** @type {number} */ seed) {
  const r = random(seed);
  const start = Date.UTC(2026, 10, 2, 12) + r.int(5 * DAY);
  // What this pool is about; a pool where everything happens at once shows little.
  const about = {
    codex: r.chance(0.35), keys: r.chance(0.45), priorities: r.chance(0.4), caps: r.chance(0.3), extra: r.chance(0.35),
    prefer: r.chance(0.6), expiry: r.chance(0.45), routes: r.chance(0.35), cordons: r.chance(0.3), advisor: r.chance(0.3), odd: r.chance(0.25),
    ends: r.chance(0.2), reserve: r.chance(0.1), local: r.chance(0.12), spread: r.chance(0.55), refusals: r.chance(0.4), rolls: r.chance(0.15), family: false,
  };
  // Half of the pools are set for one mechanism, so that its rarer turns come up as well.
  Object.assign(about, r.pick([{}, {}, {},
    { expiry: true, spread: true, priorities: r.chance(0.2), rolls: true, caps: false, codex: r.chance(0.5) },
    { extra: true, caps: true, advisor: r.chance(0.6), prefer: true, spread: r.chance(0.5) },
    { advisor: true, routes: r.chance(0.6), priorities: r.chance(0.5), family: true },
  ]));
  let made = 0;

  const used = () => r.pick([0, 0.01, r.between(0, 0.5), r.between(0.3, 0.9), r.between(0.85, 0.99), r.between(0.95, 1), 0.98, 1, r.between(1, 1.1)]);
  const share = () => Number(used().toFixed(r.pick([2, 2, 3, 6])));
  const threshold = () => r.pick([0.98, 0.9, 0.8, 0.5, 1]);
  const table = (/** @type {() => number} */ value) =>
    Object.fromEntries(BUCKET_THRESHOLDS.filter(() => r.chance(0.35)).map(b => [b, value()]));

  function entry() {
    const n = made++;
    const codex = about.codex && r.chance(0.5);
    const key = about.keys && r.chance(0.45);
    /** @type {any} */
    const e = { name: about.odd && r.chance(0.2) ? `odd\u001b[31m ${n}` : `acct-${n}`, type: key ? 'apikey' : 'oauth' };
    if (!(about.odd && r.chance(0.3))) e.id = about.odd && r.chance(0.1) ? 'shared-id' : `id-${n}`;
    if (codex) Object.assign(e, { provider: 'codex', accountId: `chatgpt-${n}` });
    if (key) {
      e.apiKey = `key-${n}`;
      if (r.chance(0.4)) e.upstream = 'https://backend.example';
      if (r.chance(0.2)) e.models = [r.pick([OWNED, `${OWNED}[1m]`, 'claude-opus-4-8'])];
      if (r.chance(0.2)) e.stripRequestFields = ['tools.advisor'];
      if (r.chance(0.2)) e.credit = { amount: 100, cycleStart: `2026-10-${String(1 + r.int(28)).padStart(2, '0')}` };
    } else {
      Object.assign(e, { accessToken: `at-${n}`, refreshToken: `rt-${n}`, expiresAt: start + 60 * DAY });
      if (!codex) Object.assign(e, { accountUuid: `person-${r.int(3)}`, orgUuid: r.chance(0.8) ? `org-${r.int(3)}` : null });
      if (r.chance(0.7)) e.rateLimitTier = r.pick(['default_claude_max_20x', 'default_claude_max_5x', 'default_claude_ai', 'something_new']);
      if (r.chance(0.1)) e.hasClaudePro = true;
      if (r.chance(0.1)) e.hasClaudeMax = true;
      if (r.chance(0.05)) e.longLived = true;
      if (r.chance(0.1)) e.refreshTokenExpiresAt = start + 20 * DAY;
    }
    if (about.priorities) e.priority = r.pick([0, 0, 1, 1, 2, 5]);
    if (r.chance(0.06)) e.disabled = true;
    if (about.cordons && r.chance(0.2)) e.cordoned = true;
    if (about.reserve && r.chance(0.4)) e.afterResets = true;
    if (about.caps) {
      if (r.chance(0.35)) e.maxUsage = r.chance(0.5) ? r.pick([0.6, 0.8, 0.95, 0, 1]) : table(() => r.pick([0.6, 0.9, 0.98, 0]));
      if (r.chance(0.2)) e.maxSpend = r.pick([0, 5, 50]);
      if (r.chance(0.35)) e.switchThreshold = r.chance(0.5) ? threshold() : table(threshold);
    }
    if (about.extra && !key && !codex && r.chance(0.6)) {
      e.allowExtraUsage = true;
      if (about.prefer && r.chance(0.6)) e.preferExtraUsage = true;
    }
    if (about.ends && r.chance(0.4)) e.endsAt = start + r.pick([HOUR, 6 * HOUR, 2 * DAY, 10 * DAY, -HOUR]);
    if (about.local && key && r.chance(0.5)) Object.assign(e, { localAI: true, modelMap: { [LOCAL]: 'gpt-oss-20b' } });
    if (r.chance(0.1)) e.routing = `socks5h://proxy-${n}.example:1080`;
    if (r.chance(0.2)) e.displayOrder = r.int(9);
    return e;
  }

  const routes = () => (about.routes && r.chance(0.8) ? Array.from({ length: 1 + r.int(2) }, (_, i) => {
    /** @type {any} */
    const route = { match: r.pick([['*fable*'], ['*opus*', '*sonnet*'], '*haiku*', [`${OWNED}*`], ['*'], [LOCAL], ['gpt-*']]) };
    if (r.chance(0.8)) route.name = r.pick(['fast', 'deep', 'fable', `r${i}`]);
    if (r.chance(0.6)) route.accounts = Array.from({ length: 1 + r.int(3) }, () => (r.chance(0.7) ? `acct-${r.int(6)}` : r.int(6)));
    if (r.chance(0.2)) route.bucket = r.pick(['unified7dFable', 'unified7dSonnet', 'unified7d', 'custom']);
    if (r.chance(0.3)) route.color = 'cyan';
    return route;
  }) : []);
  const distribution = () => (about.spread ? r.pick([true, true, 'adaptive', 'adaptive', 'load', false]) : false);
  const adaptive = () => ({
    ...(r.chance(0.6) ? { scoring: 'pressure' } : {}), ...(r.chance(0.4) ? { pressureFiveHour: true } : {}),
    ...(r.chance(0.5) ? { fiveHourSoftMargin: r.pick([0.1, 0.3, 0.5]) } : {}), ...(r.chance(0.2) ? { maxBurnBoost: 2 } : {}),
  });
  const expiry = () => ({
    enabled: about.expiry && r.chance(0.9), ...(r.chance(0.5) ? { tolerance: r.pick([0, 1, 1.5, 3]) } : {}), ...(r.chance(0.2) ? { preempt: false } : {}),
    ...(r.chance(about.rolls ? 0.75 : 0.4) ? { reclaimHours: r.pick([6, 24, 48, 160]) } : {}), ...(r.chance(0.5) ? { reclaimAcrossOrganizations: true } : {}),
  });
  const setting = {
    switchThreshold: () => (r.chance(0.6) ? r.pick([0.98, 0.98, 0.9, 0.5]) : table(threshold)),
    routes, distributeSessions: distribution, adaptive, expiryRouting: expiry,
    preferSoonestWeeklyReset: () => r.chance(0.25), switchOnSessionReset: () => r.chance(0.85),
    advisorEligibility: () => r.pick(['strict', 'strict', 'prefer']),
    sessionAdvice: () => ({ enabled: r.chance(0.7), ask: r.chance(0.5), ...(r.chance(0.3) ? { maxContextTokens: 1000 } : {}) }),
  };
  // Fixed at construction: no reload carries it. Most windows are short, so that they lapse between two requests.
  const ramp = () => r.pick([null, null, { windowMs: 1000, stepMs: 100 }, { windowMs: r.pick([500, 5000]), stepConc: 2, pollMs: 5 }, { startConc: 2, windowMs: 60000 }, { enabled: false }]);
  const settings = () => ({ ...Object.fromEntries(Object.entries(setting).map(([key, make]) => [key, make()])), ramp: ramp() });

  const accounts = Array.from({ length: 1 + r.int(6) }, entry);
  const first = { now: start, accounts, settings: settings() };

  /** @param {any} am @param {() => number} clock @param {(op: any) => any} run */
  function play(am, clock, run) {
    const state = () => am().accounts;
    const index = () => r.int(state().length);
    const model = () => (about.codex && r.chance(0.35) ? r.pick(CODEX_MODELS) : r.chance(0.08) ? OWNED : about.local && r.chance(0.3) ? LOCAL : r.chance(0.05) ? null : about.family && r.chance(0.5) ? 'claude-fable-5' : r.pick(MODELS));
    const provider = (/** @type {string|null} */ m) => (about.codex && (m?.startsWith('gpt') ? r.chance(0.95) : r.chance(0.05)) ? 'codex' : 'anthropic');
    const advisor = () => (about.advisor && r.chance(0.6) ? r.pick(['claude-fable-5', 'claude-opus-4-8', 'claude-sonnet-5']) : null);
    const session = () => (r.chance(0.85) ? `s${r.int(5)}` : null);
    const reset = (/** @type {number} */ whole) => { const span = about.rolls && r.chance(0.5) ? whole * 0.12 : whole; return Math.floor((clock() + (r.chance(0.15) ? Math.ceil(r.next() * 3) * span / 4 : r.next() * span)) / 1000); };

    function headers(/** @type {number} */ i, /** @type {string|null} */ m, rejected = false) {
      const a = state()[i];
      /** @type {Record<string, string>} */
      const h = {};
      if (a.provider === 'codex') {
        h['x-codex-primary-used-percent'] = String(rejected ? 100 : Math.round(share() * 100));
        h['x-codex-primary-window-minutes'] = '10080';
        h['x-codex-primary-reset-at'] = String(reset(7 * DAY));
        if (r.chance(0.6)) {
          h['x-codex-secondary-used-percent'] = String(Math.round(share() * 100));
          h['x-codex-secondary-window-minutes'] = '300';
          h['x-codex-secondary-reset-at'] = String(reset(5 * HOUR));
        }
        if (r.chance(0.3)) h['x-codex-plan-type'] = r.pick(['plus', 'pro']);
        if (r.chance(0.3)) h['x-codex-active-limit'] = r.pick(['codex', 'spark']);
        return h;
      }
      if (a.type === 'apikey') {
        for (const quota of ['tokens', 'requests']) {
          if (r.chance(0.4)) continue;
          h[`anthropic-ratelimit-${quota}-limit`] = '1000';
          h[`anthropic-ratelimit-${quota}-remaining`] = String(rejected ? 0 : r.int(1001));
          h[`anthropic-ratelimit-${quota}-reset`] = new Date(clock() + r.next() * HOUR).toISOString();
        }
        return h;
      }
      const unified = 'anthropic-ratelimit-unified-';
      const q = a.quota;
      // The same window goes on until its reset; a new one starts with a new time.
      const at = (/** @type {number|null} */ known, /** @type {number} */ span) => (known && known > clock() ? String(known / 1000) : String(reset(span)));
      // A reset alone, left behind by a window that nothing was read of.
      if (r.chance(0.05)) h[`${unified}5h-reset`] = at(q.unified5hReset, 5 * HOUR);
      else if (r.chance(0.9)) {
        h[`${unified}5h-utilization`] = String(rejected && r.chance(0.5) ? 1 : share());
        h[`${unified}5h-reset`] = at(q.unified5hReset, 5 * HOUR);
      }
      if (r.chance(0.9)) {
        h[`${unified}7d-utilization`] = String(rejected ? r.pick([1, 0.99]) : share());
        h[`${unified}7d-reset`] = at(q.unified7dReset, 7 * DAY);
      }
      if (m?.includes('fable')) {
        h[`${unified}7d_oi-utilization`] = String(rejected ? 1 : share());
        h[`${unified}7d_oi-reset`] = at(q.unified7dFableReset, 7 * DAY);
      }
      if (r.chance(0.7)) h[`${unified}status`] = rejected ? 'rejected' : r.pick(['allowed', 'allowed', 'allowed_warning']);
      if (rejected && r.chance(0.5)) Object.assign(h, { [`${unified}5h-status`]: 'allowed', [`${unified}7d-status`]: r.pick(['allowed', 'rejected']) });
      return h;
    }

    function usage(/** @type {number} */ i) {
      const iso = (/** @type {number} */ span) => new Date(reset(span) * 1000).toISOString();
      const window = (/** @type {number} */ span) => ({ utilization: Number((share() * 100).toFixed(1)), resets_at: r.chance(0.92) ? iso(span) : null });
      if (state()[i].provider === 'codex') {
        const w = (/** @type {number} */ seconds) => ({ used_percent: Math.round(share() * 100), limit_window_seconds: seconds, reset_at: reset(seconds * 1000) });
        return {
          plan_type: r.pick(['plus', 'pro', 'team']), rate_limit: { primary_window: w(604800), secondary_window: r.chance(0.6) ? w(18000) : null },
          ...(r.chance(0.3) ? { rate_limit_reset_credits: { available_count: r.int(3) } } : {}),
          ...(r.chance(0.3) ? { additional_rate_limits: [{ limit_name: 'Spark', metered_feature: 'spark', rate_limit: { primary_window: w(604800) } }] } : {}),
        };
      }
      /** @type {any} */
      const p = {};
      if (r.chance(0.85)) p.five_hour = window(5 * HOUR);
      if (r.chance(0.92)) p.seven_day = window(7 * DAY);
      if (r.chance(0.8)) {
        const scoped = (/** @type {string} */ name) => ({ kind: 'weekly_scoped', group: 'weekly', percent: Number((share() * 100).toFixed(1)), resets_at: r.chance(0.85) ? iso(7 * DAY) : null, scope: { model: { display_name: name } } });
        p.limits = [...(p.five_hour ? [{ kind: 'session', percent: 1 }] : []), ...['Fable', 'Sonnet', 'Opus', 'Haiku'].filter(() => r.chance(0.35)).map(scoped)];
      }
      if (state()[i].allowExtraUsage || r.chance(0.15)) {
        p.extra_usage = { is_enabled: r.chance(0.85), currency: 'USD' };
        p.spend = { used: { amount_minor: r.pick([0, 100, 600, 6000]), currency: 'USD', exponent: 2 }, limit: { amount_minor: 10000, currency: 'USD', exponent: 2 } };
      }
      return p;
    }

    /** The week of an account begins anew, or a later answer dates it a week on. */
    function roll(/** @type {number} */ i) {
      const q = state()[i].quota;
      const unified = 'anthropic-ratelimit-unified-';
      const next = String(Math.floor(((q.unified7dReset ?? clock()) + 7 * DAY) / 1000));
      if (state()[i].provider === 'codex') {
        run({ op: 'headers', index: i, model: null, status: 200, headers: { 'x-codex-primary-used-percent': String(r.int(10)), 'x-codex-primary-window-minutes': '10080', 'x-codex-primary-reset-at': next } });
        return;
      }
      const fable = q.unified7dFableReset && r.chance(0.6) ? { [`${unified}7d_oi-utilization`]: '0.02', [`${unified}7d_oi-reset`]: String(Math.floor((q.unified7dFableReset + 7 * DAY) / 1000)) } : {};
      run({ op: 'headers', index: i, model: null, status: 200, headers: { [`${unified}7d-utilization`]: String(r.pick([0, 0.01, 0.1])), [`${unified}7d-reset`]: next, ...fable } });
    }

    /** Several requests at once on one account, some of which the ramp holds back. */
    function burst(/** @type {number} */ i) {
      let taken = 0;
      for (let n = 2 + r.int(5); n > 0; n--) {
        if (run({ op: 'admit', index: i }).taken) taken++;
        if (r.chance(0.3)) run({ op: 'clock', now: clock() + r.pick([100, 250, 1000]) });
      }
      while (taken-- > 0) run({ op: 'release', index: i, successful: r.chance(0.8) });
    }

    /** One client request with its attempts, as the server makes them. */
    function request() {
      const m = model();
      const p = provider(m);
      const ask = { model: m, advisor: p === 'anthropic' ? advisor() : null, session: session(), provider: p, reserve: about.reserve && r.chance(0.3) };
      const open = !!ask.session && r.chance(0.7);
      if (open) run({ op: 'begin', session: ask.session, metadata: r.chance(0.5) ? { sessionId: `client-${ask.session?.slice(1) % 2}`, client: 'cli' } : null });
      /** @type {number[]} */
      const exclude = [];
      let usable = false;
      let next = null;
      for (let attempt = 0; attempt < 4; attempt++) {
        run({ op: 'observe', session: ask.session, model: m });
        const account = next ?? run({ op: 'select', ...ask, exclude: [...exclude] }).account;
        next = null;
        if (account == null) break;
        if (ask.session) run({ op: 'record', index: account, session: ask.session, model: m });
        if (r.chance(0.15)) burst(account);
        let sent = r.chance(0.7) && run({ op: 'admit', index: account }).taken;
        // It waits: the pause ends, or the ramp has grown.
        if (!sent && r.chance(0.5)) {
          const { pausedUntil } = state()[account];
          const until = pausedUntil > clock() ? pausedUntil + r.pick([0, 1, 400]) : clock() + r.pick([5, 250, 1000, 30 * SECOND]);
          run({ op: 'clock', now: Math.ceil(until) });
          sent = run({ op: 'admit', index: account }).taken;
        }
        const paced = r.chance(0.3);
        if (paced) run({ op: 'activity', index: account, open: true });
        if (r.chance(0.2)) run({ op: 'clock', now: clock() + r.int(30 * SECOND) });
        const outcome = r.chance(0.72) ? 'served' : r.pick(['quota', 'quota', 'rate', 'overload', ...(about.refusals ? ['policy', 'credits', 'plan', 'key', 'billing', 'proxy', 'refused'] : [])]);
        const kind = state()[account].type;
        const release = () => { if (sent) run({ op: 'release', index: account, successful: outcome === 'served' }); if (paced) run({ op: 'activity', index: account, open: false }); };
        if (outcome === 'served') {
          run({ op: 'headers', index: account, headers: headers(account, m), model: m, status: 200 });
          run({ op: 'unlimited', index: account });
          run({ op: 'confirm', index: account, session: ask.session, provider: p });
          if (about.refusals) {
            run({ op: 'allowed', index: account });
            run({ op: 'credential-served', index: account });
            run({ op: 'billing-served', index: account });
            if (m) run({ op: 'family-served', index: account, model: m });
          }
          if (r.chance(0.5)) run({ op: 'tokens', index: account, session: ask.session, model: m, usage: { input_tokens: r.int(100), output_tokens: r.int(900), cache_read_input_tokens: r.int(200000), cache_creation_input_tokens: r.int(5000) } });
          release();
          usable = true;
          break;
        }
        exclude.push(account);
        switch (outcome) {
          case 'quota':
            run({ op: 'headers', index: account, headers: headers(account, m, true), model: m, status: 429 });
            // A family's own limit is no hold of the account.
            if (r.chance(0.6)) run({ op: 'limited', index: account, seconds: r.pick([30, 600, 3600]) });
            break;
          case 'rate': run({ op: 'pause', index: account, seconds: r.pick([2, 10, 45]) }); break;
          case 'policy': run({ op: 'denied', index: account }); break;
          case 'credits': if (m) run({ op: 'family-refused', index: account, model: m, reason: r.pick(['not-in-plan', 'allowance-spent']) }); break;
          case 'plan': if (m) run({ op: 'model-denied', index: account, model: m }); break;
          case 'key': if (kind === 'apikey' || r.chance(0.2)) run({ op: 'credential', index: account }); break;
          case 'billing': if (kind === 'apikey') run({ op: 'billing', index: account }); break;
          case 'refused': run({ op: 'refused', index: account }); break;
          case 'proxy': run({ op: 'routing-failed', index: account }); break;
          default: break;
        }
        release();
        if (['rate', 'overload'].includes(outcome)) next = run({ op: 'alternate', ...ask, exclude: [...exclude] });
        else if (r.chance(0.1)) break;
      }
      if (open) run({ op: 'end', session: ask.session, usable: r.chance(0.1) ? null : usable });
    }

    function clockStep() {
      const ahead = state().flatMap((/** @type {any} */ a) => [
        a.quota.unified5hReset, a.quota.unified7dReset, a.quota.unified7dFableReset, a.quota.unified7dSonnetReset, a.rateLimitedUntil, a.pausedUntil, a.rampStartedAt && a.rampStartedAt + am().ramp.windowMs,
        a.entitlementDeniedUntil, a.billingRejectedUntil, a.credentialRejectedUntil, a.endsAt]).filter((/** @type {any} */ t) => t > clock()).sort((/** @type {number} */ x, /** @type {number} */ y) => x - y);
      const to = ahead.length && r.chance(0.5) ? ahead[r.int(Math.min(3, ahead.length))] + r.pick([0, 1, 1000])
        : clock() + r.pick([r.int(MINUTE), r.int(5 * MINUTE), r.int(HOUR), r.int(6 * HOUR), r.int(2 * DAY)]);
      run({ op: 'clock', now: Math.ceil(to) });
    }

    const ask = () => { const m = model(); return { model: m, advisor: advisor(), provider: provider(m), session: session() }; };
    const reload = () => {
      const names = Object.keys(setting).filter(() => r.chance(0.2));
      const chosen = names.length ? names : [r.pick(Object.keys(setting))];
      run({ op: 'reload', settings: Object.fromEntries(chosen.map(k => [k, /** @type {any} */ (setting)[k]()])), drain: r.chance(0.85) });
    };

    // A pool that has been running: some of it is known.
    for (let i = 0; i < state().length; i++) {
      if (r.chance(0.75)) run({ op: 'usage', index: i, payload: usage(i) });
      else if (r.chance(0.5)) run({ op: 'headers', index: i, headers: headers(i, r.pick(MODELS)), model: null, status: 200 });
    }
    if (r.chance(0.6)) run({ op: 'start' });
    if (r.chance(0.04)) {
      const weeks = state().map((/** @type {any} */ _, /** @type {number} */ i) => ({ i, used: r.between(0, 0.2), pace: r.between(0, 0.004), reset: reset(7 * DAY) + 3 * 86400 }))
        .filter((/** @type {any} */ w) => state()[w.i].type === 'oauth' && state()[w.i].provider !== 'codex');
      const steps = Array.from({ length: 200 }, (_, n) => {
        const now = clock() + n * 15 * MINUTE;
        return { now, fiveHour: String(Math.floor((now + HOUR) / 1000)), weeks: weeks.map((/** @type {any} */ w) => [w.i, (w.used + n * w.pace).toFixed(4), String(w.reset)]) };
      });
      run({ op: 'history', steps });
      run({ op: 'status', detail: false });
    }

    const length = 8 + r.int(28);
    for (let n = 0; n < length; n++) {
      if (!state().length) run({ op: 'add', entry: entry() });
      const i = index();
      if (about.rolls && r.chance(0.12)) { roll(i); continue; }
      if (about.rolls && r.chance(0.04)) { run({ op: 'reload', settings: { distributeSessions: r.pick([false, true, 'adaptive']) }, drain: true }); continue; }
      const roll_ = r.next();
      if (roll_ < 0.42) request();
      else if (roll_ < 0.56) clockStep();
      else if (roll_ < 0.62) run({ op: 'usage', index: i, payload: usage(i) });
      else if (roll_ < 0.70) run({ op: 'questions', index: i, ...ask(), recheck: r.chance(0.3), named: r.chance(0.3), manual: r.chance(0.5), list: Array.from({ length: 1 + r.int(3) }, index) });
      else if (roll_ < 0.74) run({ op: 'preview', ...ask() });
      else if (roll_ < 0.77) run({ op: 'host', ...ask() });
      else if (roll_ < 0.80) run({ op: 'status', detail: r.chance(0.3) });
      else if (roll_ < 0.81) run({ op: 'adaptive', model: model(), provider: r.pick([null, 'anthropic', 'codex']) });
      else if (roll_ < 0.83) run({ op: 'advice', session: r.pick([`client-${r.int(2)}`, `s${r.int(5)}`]) });
      else if (roll_ < 0.84) run({ op: 'account-of', session: r.pick([`client-${r.int(2)}`, `s${r.int(5)}`]) });
      else if (roll_ < 0.86) run({ op: r.pick(['poll', 'summary', 'poll']) });
      else if (roll_ < 0.89) run({ op: 'switch', index: i });
      else if (roll_ < 0.90) run({ op: 'disable', index: i, value: r.chance(0.5) });
      else if (roll_ < 0.915) run({ op: 'cordon', index: i, value: r.chance(0.6) });
      else if (roll_ < 0.925) run({ op: 'release-pins', index: i });
      else if (roll_ < 0.94) run(r.chance(0.75) ? { op: 'pin-route', index: i, name: r.pick(['fable', 'sonnet', 'fast', 'deep', 'route-1']) } : { op: 'unpin-route', name: r.pick(['fable', 'sonnet', 'fast']) });
      else if (roll_ < 0.95) run(r.chance(0.6) ? { op: 'pin-session', session: `client-${r.int(2)}`, name: r.chance(0.8) ? state()[i].name : r.pick([null, 'gone']) } : { op: 'cooldown', session: `client-${r.int(2)}` });
      else if (roll_ < 0.965) reload();
      else if (roll_ < 0.972) run({ op: 'edit', index: i, fields: r.pick([{ priority: r.int(3) }, { maxUsage: r.pick([null, 0.7]) }, { switchThreshold: r.pick([null, 0.6]) }, { endsAt: r.pick([null, clock() + 2 * DAY]) }, { afterResets: r.chance(0.5) }]) });
      else if (roll_ < 0.976) run({ op: 'profile', index: i, profile: r.pick([{ hasClaudeMax: false, hasClaudePro: false }, { hasClaudeMax: true, hasClaudePro: false, rateLimitTier: 'default_claude_max_20x' }, { hasClaudeMax: false, hasClaudePro: true }]) });
      else if (roll_ < 0.98) run({ op: 'sign-in', index: i, expiresAt: clock() + 30 * DAY });
      else if (roll_ < 0.985) run({ op: 'add', entry: entry() });
      else if (roll_ < 0.992) run({ op: 'remove', index: i });
      else run({ op: 'restart', settings: settings(), accounts: state().map((/** @type {any} */ a) => a.entry).filter(() => r.chance(0.95)) });
    }
    run({ op: 'status', detail: true });
  }
  return { first, play };
}
