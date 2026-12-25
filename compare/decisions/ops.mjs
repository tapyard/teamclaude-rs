// Every operation of a random trace, as the sample's AccountManager carries it out. The counterpart in Rust is
// `Replay::apply` in src/account_manager/tests/decisions.rs: the two must name and shape everything alike.

/** @param {any} am @param {any} account */
const at = (am, account) => (account ? account.index : null);

// Learned quota fields come in the order they were learned in; Rust has one order for them.
const LEARNED = ['planType', 'codexModelLimits', 'codexModelBuckets', 'resetCredits', 'claudeResetHoldUntil'];

function status(/** @type {any} */ am, /** @type {boolean} */ detail) {
  const s = JSON.parse(JSON.stringify(am.getStatus({ sessionDetail: detail })));
  for (const a of s.accounts) {
    const { outsideSpend, forecast, ...quota } = a.quota;
    /** @type {Record<string, any>} */
    const out = {};
    for (const [k, v] of Object.entries(quota)) if (!LEARNED.includes(k)) out[k] = v;
    for (const k of LEARNED) if (k in quota) out[k] = quota[k];
    a.quota = { ...out, outsideSpend, forecast };
  }
  return s;
}

/** The saved state without `armedAt`, which the sample takes from a clock of its own. */
function saved(/** @type {any} */ am) {
  const rows = JSON.parse(JSON.stringify(am.exportQuotaState()));
  for (const row of rows) for (const r of row.profile.familyRefusals) delete r.armedAt;
  return rows;
}

const set = (/** @type {number[]|undefined} */ list) => new Set(list ?? []);

/**
 * @param {any} env  { am, make, sample, carried, clock }
 * @param {any} op
 */
export function apply(env, op) {
  const { am, sample } = env;
  const account = am.accounts[op.index];
  switch (op.op) {
    // ── Selection ──
    case 'select': {
      /** @type {any} */
      const decision = {};
      const picked = am.getActiveAccount(set(op.exclude), op.model, op.advisor, op.session, op.provider, decision, { reserve: op.reserve });
      return { account: at(am, picked), rolledOff: decision.rolledOff ? [...decision.rolledOff][0] : null };
    }
    case 'alternate':
      return at(am, am.pickAlternate(set(op.exclude), op.model, op.advisor, op.provider, { reserve: op.reserve }));
    case 'observe':
      env.carried = am.observedGeneration(op.session, op.model);
      return env.carried;
    case 'confirm':
      return void am.confirmStay(account, env.carried, op.session, op.provider);
    case 'record':
      return void am.recordSession(op.session, op.index, op.model);
    case 'begin':
      return void am.beginSession(op.session, op.metadata);
    case 'end':
      return void am.endSession(op.session, op.usable);
    case 'preview':
      return am.previewRouteIndex(op.model, op.provider);
    case 'host':
      return at(am, am.conversationHost(op.session, op.model, op.advisor, op.provider));
    case 'questions':
      return {
        reason: am.unavailableReason(account, op.model, op.advisor, { recheckFamily: op.recheck, named: op.named }),
        tier: am.fallbackTier(account, op.model, op.advisor),
        parked: am.weeklyParkedBuckets(account, op.model),
        windows: am.switchWindows(account, op.model),
        cap: am.capBars(account, op.model, op.advisor),
        eligibility: am.eligibility(op.index, { manualSwitch: op.manual }),
        extra: am.onExtraUsage(op.index),
        keeps: [...am.cordonKeeps(op.session, op.model)],
        remaining: am.cordonRemaining(op.index),
        pool: am.poolQuotaReadings(account, op.model, op.advisor, op.provider),
        list: at(am, am.pinListChoice(op.list.map((/** @type {number} */ i) => am.accounts[i]), op.model, op.advisor)),
      };
    case 'adaptive':
      return am.adaptiveStats(op.model, op.provider);
    case 'account-of':
      return am.sessionAccount(op.session);
    case 'advice':
      return am.sessionAdvice(op.session);
    case 'cooldown':
      return am.noteAdviceCooldown(op.session);
    case 'status':
      return status(am, op.detail);
    case 'summary':
      return am.getQuotaSummary();
    case 'poll':
      return am.refreshExpiredQuotas();
    case 'start':
      return at(am, am.selectActiveAccount());
    // ── What upstream says ──
    case 'headers':
      return void am.updateQuota(op.index, op.headers, op.model, op.status);
    case 'usage':
      if (account.provider === 'codex') return void am.applyCodexUsageData(op.index, sample.normalizeCodexUsagePayload(op.payload));
      return void am.applyUsageData(op.index, sample.normalizeUsagePayload(op.payload));
    case 'profile':
      return void am.applyProfileData(op.index, op.profile);
    case 'tokens':
      return void am.recordTokenUsage(op.index, op.session, op.model, op.usage);
    case 'limited':
      return void am.markRateLimited(op.index, op.seconds);
    case 'unlimited':
      return void am.clearRateLimited(op.index);
    case 'denied':
      return am.markEntitlementDenied(op.index, { detail: 'policy' });
    case 'allowed':
      return void am.clearEntitlementDenied(account, account.entitlementEpoch);
    case 'model-denied':
      return am.markModelDenied(op.index, op.model, { detail: 'plan' });
    case 'family-refused':
      return am.markFamilyRefused(op.index, op.model, { reason: op.reason });
    case 'family-served':
      return void am.clearFamilyRefused(account, op.model, account.familyRefusalEpoch);
    case 'routing-failed':
      return am.markRoutingFailed(op.index);
    case 'refused':
      return void am.markRefused(account, { code: 'account_on_hold', message: 'on hold', link: null });
    case 'credential':
      return void am.markCredentialRejected(op.index, 'upstream answered 401');
    case 'credential-served':
      return void am.clearCredentialRejected(op.index);
    case 'billing':
      return am.markBillingRejected(op.index);
    case 'billing-served':
      return void am.clearBillingRejected(op.index);
    case 'pause':
      return void am.pauseAccount(op.index, op.seconds);
    // admit() decides before it first waits. A client that is gone at its second look takes no slot, so a request that
    // would have waited changes nothing.
    case 'admit': {
      const before = account.inFlight;
      let looks = 0;
      void am.admit(op.index, () => looks++ > 0);
      const taken = account.inFlight > before;
      const cap = am._rampCap(account);
      return { taken, cap: cap === Infinity ? null : cap };
    }
    case 'release':
      return am.release(op.index, { successful: op.successful });
    case 'activity':
      return void (op.open ? am.beginActivity(op.index) : am.endActivity(op.index));
    case 'sign-in':
      return void am.updateAccountTokens(op.index, { accessToken: `new-${op.index}`, refreshToken: `fresh-${op.index}`, expiresAt: op.expiresAt });
    // ── The operator ──
    case 'switch':
      return am.setCurrentAccount(op.index);
    case 'disable':
      return void am.setDisabled(op.index, op.value);
    case 'cordon':
      return void am.setCordoned(op.index, op.value);
    case 'release-pins':
      return am.releasePins(op.index);
    case 'pin-route': {
      const { ok, reason } = am.setRoutePin(op.name, op.index);
      return ok ? null : reason;
    }
    case 'unpin-route':
      return void am.clearRoutePin(op.name);
    case 'pin-session':
      return am.sessionPins.set(op.session, op.name);
    case 'add':
      return am.addAccount(op.entry);
    case 'remove':
      return void am.removeAccount(op.index);
    case 'edit':
      // What a reload copies onto a running account.
      for (const [key, value] of Object.entries(op.fields)) account[key] = value;
      return undefined;
    case 'reload': {
      const s = op.settings;
      if ('switchThreshold' in s) am.switchThreshold = s.switchThreshold;
      if ('routes' in s) am.setRoutes(s.routes);
      if ('distributeSessions' in s) am.setDistributeSessions(s.distributeSessions, { drain: op.drain });
      if ('adaptive' in s) am.setAdaptive(s.adaptive);
      if ('expiryRouting' in s) am.setExpiryRouting(s.expiryRouting);
      if ('preferSoonestWeeklyReset' in s) am.setPreferSoonestWeeklyReset(s.preferSoonestWeeklyReset);
      if ('switchOnSessionReset' in s) am.setSwitchOnSessionReset(s.switchOnSessionReset);
      if ('advisorEligibility' in s) am.setAdvisorEligibility(s.advisorEligibility);
      if ('sessionAdvice' in s) am.setSessionAdvice(s.sessionAdvice);
      return undefined;
    }
    // ── The process ──
    case 'clock':
      return void env.clock(op.now);
    case 'history':
      // A sample every quarter of an hour, with the week creeping up between them.
      for (const step of op.steps) {
        env.clock(step.now);
        for (const [i, used, reset] of step.weeks) am.updateQuota(i, {
          'anthropic-ratelimit-unified-7d-utilization': used, 'anthropic-ratelimit-unified-7d-reset': reset,
          'anthropic-ratelimit-unified-5h-utilization': used, 'anthropic-ratelimit-unified-5h-reset': step.fiveHour }, null, 200);
        am.sampleQuotaSeries();
      }
      return am.quotaSeries.revision;
    case 'restart': {
      const quota = saved(am);
      const affinity = JSON.parse(JSON.stringify(am.exportAffinityState()));
      env.am = env.make(op);
      env.am.restoreQuotaState(quota);
      env.am.restoreAffinityState(affinity);
      return { quota, affinity };
    }
    default:
      throw new Error(`no such operation: ${op.op}`);
  }
}
