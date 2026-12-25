//! The quota series and the fleet forecast (`src/account-manager.js`, 8786–8893).

use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use super::{AccountManager, AccountRef};
use crate::clock::now_ms;
use crate::fleet_forecast::{
    AccountState, BUSIER_LOAD_FACTOR, BucketThresholds, FleetAccount, FleetForecast, FleetInput, Outage,
    fleet_timeline, forecast_fleet,
};
use crate::js::value::number;
use crate::provider::{DEFAULT_PROVIDER, is_subscription_account};
use crate::quota_series::QuotaReading;
use crate::quota_summary::{build_quota_summary, quota_tier};

/// Both answers for one state of the series and one minute: status is polled every few seconds, and a minute moves
/// neither much.
#[derive(Clone, Debug)]
pub(super) struct FleetForecasts {
    key: (u64, u64, f64),
    forecast: Option<FleetForecast>,
    timeline: Option<Value>,
}

impl AccountManager {
    /// The accounts a fleet forecast covers: Claude subscriptions in rotation with an entry id, which keys their history.
    /// Codex is a pool of its own, and an API key meters no window.
    fn fleet_forecast_accounts(&self) -> Vec<(String, AccountRef)> {
        let covered = |account: &AccountRef| {
            let a = account.borrow();
            let id = a.id.clone().filter(|id| !id.is_empty())?;
            (a.provider == DEFAULT_PROVIDER && is_subscription_account(&*a) && !a.disabled)
                .then(|| (id, account.clone()))
        };
        self.list().iter().filter_map(covered).collect()
    }

    /// Take one sample per forecast account that is due, from the readings already held, and drop what is too old or of
    /// an account that is gone. Whether the series changed, for the caller to write it.
    pub fn sample_quota_series(&self, now: f64) -> bool {
        // An old reading left after its reset would read as spend of the new window.
        self.sweep_expired_quotas();
        let mut series = self.quota_series.borrow_mut();
        let mut changed = false;
        for (id, account) in self.fleet_forecast_accounts() {
            let a = account.borrow();
            let q = &a.quota;
            if q.unified_7d_seen_at.is_none() && q.unified_5h_seen_at.is_none() {
                continue;
            }
            let reading = QuotaReading {
                weekly: q.unified_7d,
                weekly_reset_at: q.unified_7d_reset,
                five_hour: q.unified_5h,
                five_hour_reset_at: q.unified_5h_reset,
            };
            changed |= series.record(&id, reading, now);
        }
        let live: Vec<String> =
            self.list().iter().filter_map(|a| a.borrow().id.clone()).filter(|id| !id.is_empty()).collect();
        series.prune(live.iter().map(String::as_str), now) || changed
    }

    /// When every account is out at once, and when the first is back. `None` until the series spans 48 hours, and when
    /// nothing runs out within the horizon.
    pub fn fleet_forecast_status(&self, now: f64) -> Option<FleetForecast> {
        self.fleet_forecasts(now).forecast
    }

    /// The week ahead from the same simulation: each account's state changes, by name, and the pool's outages, at the
    /// measured load and at a busier one. It answers also when nothing runs out.
    pub fn fleet_timeline_status(&self, now: f64) -> Option<Value> {
        self.fleet_forecasts(now).timeline
    }

    fn fleet_forecasts(&self, now: f64) -> FleetForecasts {
        let series = self.quota_series.borrow();
        let key = (series.instance, series.revision, (now / 60_000.0).floor());
        if let Some(cached) = self.fleet_forecast_cache.borrow().as_ref().filter(|cached| cached.key == key) {
            return cached.clone();
        }
        let mut covered = self.fleet_forecast_accounts();
        covered.retain(|(id, _)| !series.samples(id).is_empty());
        let mut thresholds = IndexMap::new();
        let mut accounts = Vec::new();
        for (id, account) in &covered {
            let a = account.borrow();
            let limits = BucketThresholds {
                weekly: self.threshold_for("unified7d", Some(&a)),
                five_hour: self.threshold_for("unified5h", Some(&a)),
            };
            thresholds.insert(id.clone(), limits);
            accounts.push(FleetAccount {
                id: id.clone(),
                weekly: a.quota.unified_7d,
                weekly_reset_at: a.quota.unified_7d_reset,
                five_hour: a.quota.unified_5h,
                five_hour_reset_at: a.quota.unified_5h_reset,
                weight: quota_tier(&a).weight,
            });
        }
        let input =
            FleetInput { series: series.all(), accounts: &accounts, thresholds: &thresholds, now, load_factor: 1.0 };
        let timeline = fleet_timeline(&input).map(|base| {
            let busier = fleet_timeline(&FleetInput { load_factor: BUSIER_LOAD_FACTOR, ..input });
            let outages = |outages: &[Outage]| -> Value { outages.iter().map(Outage::to_json).collect() };
            // Status names accounts; the id stays inside.
            let names: IndexMap<&str, String> = covered.iter().map(|(id, a)| (id.as_str(), a.name())).collect();
            let mut by_name = Map::new();
            for (id, states) in &base.accounts {
                let name = names.get(id.as_str()).unwrap_or(id);
                by_name.insert(name.clone(), states.iter().map(AccountState::to_json).collect());
            }
            json!({
                "from": number(base.from),
                "to": number(base.to),
                "accounts": by_name,
                "outages": outages(&base.outages),
                "busier": {
                    "loadFactor": number(BUSIER_LOAD_FACTOR),
                    "outages": outages(busier.as_ref().map_or(&[], |b| &b.outages)),
                },
            })
        });
        let value = FleetForecasts { key, forecast: forecast_fleet(&input), timeline };
        self.fleet_forecast_cache.replace(Some(value.clone()));
        value
    }

    /// Quota per account and for the pool, for status clients.
    pub fn get_quota_summary(&self) -> Value {
        self.refresh_expired_quotas(None, None, None);
        let now = now_ms();
        let accounts = self.list();
        let credits: Vec<Option<Value>> = accounts.iter().map(|a| self.credit_status(a, now)).collect();
        let borrowed: Vec<_> = accounts.iter().map(|a| a.borrow()).collect();
        build_quota_summary(borrowed.iter().map(|a| &**a).zip(credits))
    }
}
