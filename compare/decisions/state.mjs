// The whole state of the sample's AccountManager as a flat table of name → value, for traces to say what each operation
// changed. `state_of` in src/account_manager/tests/decisions/state.rs builds the same table from the Rust manager.
//
// Only what differs from a fresh account is written: null always means "nothing", and so do the listed false and 0.
// Left out on purpose: credentials, and `armedAt` of a family refusal, which the sample takes from another clock.

const nothing = (/** @type {any} */ v) => v === null || v === undefined;

const entries = (/** @type {any} */ map) => Object.fromEntries(map);
const sorted = (/** @type {Iterable<[string, any]>} */ list) =>
  Object.fromEntries([...list].sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));

/** An observation of rollover.js with its chain of held rolls. */
function observation(/** @type {any} */ obs) {
  if (!obs) return null;
  const windows = (/** @type {any} */ m) => (m ? entries(m) : null);
  const holds = [];
  for (let h = obs.unescaped; h; h = h.prev) {
    holds.push([h.kind, h.kind === 'preemption' ? h.gen : null, h.idx, windows(h.windows), h.provider ?? null]);
  }
  return [obs.idx ?? null, obs.gen, windows(obs.windows), obs.provider ?? null, windows(obs.handedBack), holds];
}

/** Paid overage with every field: a test of the sample gives the few it needs, a typed one has them all. */
export const spendOf = (/** @type {any} */ s) => s && {
  enabled: s.enabled === true, usedMinor: s.usedMinor ?? null, limitMinor: s.limitMinor ?? null, currency: s.currency ?? null,
  exponent: s.exponent ?? 2, userDisabled: s.userDisabled === true, disabledReason: s.disabledReason ?? null,
};

// Fields copied as they are, with the value that means nothing.
const ACCOUNT = {
  id: null, name: null, type: null, provider: 'anthropic', upstream: null, accountUuid: null, orgUuid: null, orgName: null,
  organizationType: null, rateLimitTier: null, seatTier: null, hasClaudeMax: null, hasClaudePro: null, subscriptionLost: null,
  priority: 0, displayOrder: null, disabled: false, cordoned: false, endsAt: null, maxUsage: null, maxSpend: null, switchThreshold: null,
  allowExtraUsage: false, preferExtraUsage: false, afterResets: false, localAI: false, modelMap: null, models: null, stripRequestFields: null,
  longLived: false, status: 'active', errorReason: null, probing: false, requalify: false, sessionResetPending: false,
  rateLimitedUntil: null, throttledAt: null, entitlementDeniedUntil: null, entitlementDenial: null, entitlementEpoch: 0,
  modelDenialEpoch: 0, familyRefusalEpoch: 0, routingFailedUntil: null, credentialRejectedUntil: null, credentialRejections: 0,
  billingRejectedUntil: null, billingHold: null, billingRejections: 0, inFlight: 0, activitySeq: 0, activityOpen: 0, activityEndedAt: 0,
  rampStartedAt: null, pausedUntil: null,
};
const QUOTA = [
  'tokensLimit', 'tokensRemaining', 'requestsLimit', 'requestsRemaining', 'resetsAt',
  'unified5h', 'unified7d', 'unified7dSonnet', 'unified7dFable', 'unified5hReset', 'unified7dReset', 'unified7dSonnetReset', 'unified7dFableReset',
  'unified5hSeenAt', 'unified7dSeenAt', 'unified7dSonnetSeenAt', 'unified7dFableSeenAt', 'unifiedStatus', 'unifiedStatusSeenAt',
  'weeklyWindowStated', 'sessionWindowStated', 'spend', 'planType', 'resetCredits', 'backend',
];
const USAGE = ['totalInputTokens', 'totalOutputTokens', 'totalCacheReadTokens', 'totalCacheCreationTokens', 'totalRequests'];

/** @param {any} am @returns {Record<string, any>} */
export function stateOf(am) {
  /** @type {Record<string, any>} */
  const out = {};
  const put = (/** @type {string} */ key, /** @type {any} */ value, /** @type {any} */ none = null) => {
    if (!nothing(value) && value !== none) out[key] = Number.isNaN(value) ? { $number: 'NaN' } : value;
  };
  const table = (/** @type {string} */ key, /** @type {any} */ value) => { if (value && Object.keys(value).length) out[key] = value; };
  put('current', am.currentIndex);
  put('manual', am._manualAccount?.index);
  table('providerCursors', sorted(am.providerCursors));
  table('routeCursors', sorted(am.routeCursors));
  table('routePins', sorted(am.routePins));
  put('turn', am._untaggedCursor, 0);
  put('probeAt', am._nextProbeAt, 0);
  put('probeInterval', am.probeIntervalMs, 60_000);
  put('gen', am._obsGen, 0);
  put('resting', observation(am._currentObs));
  table('extra', Object.fromEntries([...am._extraUsage].map(([scope, episodes]) => [scope, [...episodes.values()].map(e => [
    e.account.index, e.paid, e.hopOnly, e.model ?? null, e.provider, entries(e.advisors), e.preferred, e.usedMinorAt])])));
  put('draining', am._drainingSessions ? [...am._drainingSessions] : null);
  put('threshold', am.switchThreshold);
  put('mode', am.distributionMode, 'off');
  put('scoring', am.scoring, 'burndown');
  put('pressureFiveHour', am.pressureFiveHour, false);
  put('fiveHourSoftMargin', am.fiveHourSoftMargin, 0);
  put('advisorEligibility', am.advisorEligibility, 'strict');
  put('advisorNarrowing', am._advisorNarrowing);
  put('expiryRouting', am.expiryRouting);
  put('preferSoonest', am.preferSoonestWeeklyReset, false);
  put('switchOnSessionReset', am.switchOnSessionReset, true);
  if (am.routes.length) out.routes = am.routes;
  table('cooldowns', entries(am.adviceCooldowns));
  table('sessionPins', Object.fromEntries([...am.sessionPins.pins].map(([id, p]) => [id, [p.account, p.since, p.lastUsed]])));
  put('familyStaleMs', am.familyStaleMs, 1_800_000);
  put('statusStaleMs', am.statusStaleMs, 1_800_000);
  put('throttleProbeFloorMs', am.throttleProbeFloorMs, 60_000);
  put('series', am.quotaSeries.revision, 0);
  put('adaptiveStatsAt', am._adaptiveStatsCache?.at);

  out.accounts = am.accounts.length;
  am.accounts.forEach((/** @type {any} */ a, /** @type {number} */ i) => {
    const own = (/** @type {string} */ key, /** @type {any} */ value, /** @type {any} */ none = null) => put(`${i}.${key}`, value, none);
    for (const [key, none] of Object.entries(ACCOUNT)) own(key, a[key], none);
    table(`${i}.modelDenials`, entries(a.modelDenials ?? []));
    table(`${i}.familyRefusals`, Object.fromEntries(Object.entries(a.familyRefusals ?? {}).map(([k, { armedAt, ...r }]) => [k, r])));
    for (const key of QUOTA) own(`quota.${key}`, key === 'spend' ? spendOf(a.quota.spend) : a.quota[key]);
    table(`${i}.quota.scopedWeekly`, Object.fromEntries(Object.entries(a.quota.scopedWeekly ?? {}).map(([f, w]) => [f, [w.utilization ?? null, w.resetAt ?? null]])));
    for (const key of ['codexModelBuckets', 'codexModelLimits']) table(`${i}.quota.${key}`, a.quota[key]);
    for (const key of USAGE) own(`usage.${key}`, a.usage[key], 0);
    table(`${i}.usage.byBucket`, a.usage.byBucket);
    table(`${i}.usage.recentModels`, a.usage.recentModels);
    own('usage.lastUsed', a.usage.lastUsed);
    table(`${i}.burn`, am.burnRateLearner.export(i));
    own('conc', am.concurrencyLearner.export(i));
    table(`${i}.outside`, am.outsideSpend.export(i));
  });

  const tracker = am.sessionTracker;
  put('knownTtl', tracker.knownTtlMs, 3_600_000);
  put('activeTtl', tracker.activeTtlMs, 120_000);
  if (tracker.sessions.size) out.sessions = [...tracker.sessions.keys()];
  for (const [key, s] of tracker.sessions) {
    out[`session ${key}`] = [s.firstSeen, s.lastSeen, s.count, s.inFlight, s.starved ?? 0, s.model ?? null, s.sessionId ?? null, s.conversation ?? null,
      entries([...s.pins].map(([b, p]) => [b, [p.idx, p.at]])), entries([...s.refs].map(([b, r]) => [b, observation(r)])),
      entries([...s.tokens].map(([b, t]) => [b, [t.cacheRead, t.cacheCreation, t.input, t.output, t.context, t.reports]]))];
  }
  return JSON.parse(JSON.stringify(out));
}

/** What changed: the new values, and `null` for a name that is gone. */
export function delta(/** @type {Record<string, any>} */ before, /** @type {Record<string, any>} */ after) {
  /** @type {Record<string, any>} */
  const out = {};
  for (const [key, value] of Object.entries(after)) {
    if (!(key in before) || JSON.stringify(before[key]) !== JSON.stringify(value)) out[key] = value;
  }
  for (const key of Object.keys(before)) if (!(key in after)) out[key] = null;
  return out;
}
