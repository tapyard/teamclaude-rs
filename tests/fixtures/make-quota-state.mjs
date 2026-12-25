// Writes quota-state-node.json: what the sample's exportQuotaState() saves for the readings that
// src/account_manager/tests/persist.rs repeats. Run with a throwaway HOME:
//   HOME=$(mktemp -d) node tests/fixtures/make-quota-state.mjs <sample>/src/account-manager.js > tests/fixtures/quota-state-node.json
import { pathToFileURL } from 'node:url';

const { AccountManager } = await import(pathToFileURL(process.argv[2]).href);
const T = Date.UTC(2026, 10, 2, 12);
Date.now = () => T;
console.log = () => {};
console.error = () => {};
const oauth = (name, extra) => ({ name, type: 'oauth', accessToken: `at-${name}`, refreshToken: `rt-${name}`, expiresAt: T + 3600_000, ...extra });
const am = new AccountManager([
  oauth('max', { id: 'x1', accountUuid: 'p1', orgUuid: 'o1', hasClaudeMax: true, hasClaudePro: false, rateLimitTier: 'default_claude_max_20x' }),
  oauth('cx', { id: 'x2', provider: 'codex', accountId: 'acc' }),
  { id: 'x3', name: 'key', type: 'apikey', apiKey: 'k', credit: { amount: 200, cycleStart: '2026-11-02' } },
], 0.98);
am.updateQuota(0, {
  'anthropic-ratelimit-unified-5h-utilization': '0.2', 'anthropic-ratelimit-unified-5h-reset': '1793628000',
  'anthropic-ratelimit-unified-7d-utilization': '0.4', 'anthropic-ratelimit-unified-7d-reset': '1793880000',
  'anthropic-ratelimit-unified-7d_oi-utilization': '0.5', 'anthropic-ratelimit-unified-status': 'allowed',
}, 'claude-opus-5', 200);
am.applyUsageData(0, {
  scopedWeekly: { fable: { utilization: 0.5, resetAt: null } }, scopedWeeklyListed: true,
  resetCredits: { available: 1, applicable: 1, expiresAt: T + 1, fable: 0, fableExpiresAt: null },
});
am.applyProfileData(0, { hasClaudeMax: false, hasClaudePro: false });
am.markFamilyRefused(0, 'claude-fable-5', { reason: 'allowance-spent', detail: 'd' });
Object.values(am.accounts[0].familyRefusals)[0].armedAt = T;
am.pauseAccount(0, 5, 8);
am.markCredentialRejected(0, 'why');
am.updateQuota(1, {
  'x-codex-plan-type': 'pro', 'x-codex-primary-used-percent': '35', 'x-codex-primary-window-minutes': '10080',
  'x-codex-primary-reset-at': '1793880000',
}, 'gpt-5', 200);
am.applyCodexUsageData(1, { sevenDay: { utilization: 0.36, resetAt: 1793880000_000 }, resetCredits: { available: 2, applicable: null }, modelBuckets: [] });
am.updateQuota(2, {
  'anthropic-ratelimit-tokens-limit': '1000', 'anthropic-ratelimit-tokens-remaining': '100',
  'anthropic-ratelimit-tokens-reset': '2026-11-02T13:00:00Z',
}, 'claude-opus-5', 200);
am.recordTokenUsage(2, null, 'claude-opus-5', { input_tokens: 1_000_000, output_tokens: 0 });
// The digest of a made-up token in there looks like a secret to gitleaks; the mark must be on its line.
process.stdout.write(`${JSON.stringify({ note: 'gitleaks:allow', state: am.exportQuotaState() })}\n`);
