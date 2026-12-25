//! What one Anthropic reply cost, priced from its `usage` block (`src/anthropic-pricing.js`).
//!
//! Source: https://platform.claude.com/docs/en/about-claude/pricing, read by the sample 2026-11-06. USD per
//! million tokens, standard routing and tier; the cache columns are the page's own figures, not multipliers. A
//! model missing here is never priced as zero or guessed from a sibling.

use serde_json::Value;

use crate::js;

#[derive(Clone, Copy, Debug)]
struct PriceRow {
    input: f64,
    output: f64,
    cache_write_5m: f64,
    cache_write_1h: f64,
    cache_read: f64,
}

#[derive(Clone, Copy, Debug)]
struct ModelPrice {
    model: &'static str,
    price: PriceRow,
    /// The row for a whole request whose prompt is over this many tokens.
    long_context: Option<(f64, PriceRow)>,
    /// Fast mode's base input and output prices.
    fast: Option<(f64, f64)>,
}

const fn row(input: f64, output: f64, cache_write_5m: f64, cache_write_1h: f64, cache_read: f64) -> PriceRow {
    PriceRow { input, output, cache_write_5m, cache_write_1h, cache_read }
}

const fn plain(model: &'static str, price: PriceRow) -> ModelPrice {
    ModelPrice { model, price, long_context: None, fast: None }
}

const fn fast(model: &'static str, price: PriceRow, input: f64, output: f64) -> ModelPrice {
    ModelPrice { model, price, long_context: None, fast: Some((input, output)) }
}

const PRICES: [ModelPrice; 19] = [
    plain("claude-fable-5-1", row(10.0, 50.0, 12.5, 20.0, 0.25)),
    fast("claude-opus-5-5", row(4.0, 20.0, 5.0, 8.0, 0.2), 8.0, 40.0),
    plain("claude-sonnet-5-5", row(2.0, 10.0, 2.5, 4.0, 0.1)),
    ModelPrice {
        model: "claude-haiku-5-5",
        price: row(0.1, 0.5, 0.125, 0.2, 0.01),
        long_context: Some((100_000.0, row(0.5, 2.5, 0.625, 1.0, 0.05))),
        fast: None,
    },
    plain("claude-mythos-5-1", row(10.0, 50.0, 12.5, 20.0, 0.25)),
    plain("claude-fable-5", row(10.0, 50.0, 12.5, 20.0, 1.0)),
    plain("claude-mythos-5", row(10.0, 50.0, 12.5, 20.0, 1.0)),
    fast("claude-opus-5", row(5.0, 25.0, 6.25, 10.0, 0.5), 10.0, 50.0),
    fast("claude-opus-4-8", row(5.0, 25.0, 6.25, 10.0, 0.5), 10.0, 50.0),
    plain("claude-opus-4-7", row(5.0, 25.0, 6.25, 10.0, 0.5)),
    plain("claude-opus-4-6", row(5.0, 25.0, 6.25, 10.0, 0.5)),
    plain("claude-opus-4-5", row(5.0, 25.0, 6.25, 10.0, 0.5)),
    plain("claude-opus-4-1", row(15.0, 75.0, 18.75, 30.0, 1.5)),
    plain("claude-opus-4", row(15.0, 75.0, 18.75, 30.0, 1.5)),
    plain("claude-sonnet-5", row(2.0, 10.0, 2.5, 4.0, 0.2)),
    plain("claude-sonnet-4-6", row(3.0, 15.0, 3.75, 6.0, 0.3)),
    plain("claude-sonnet-4-5", row(3.0, 15.0, 3.75, 6.0, 0.3)),
    plain("claude-sonnet-4", row(3.0, 15.0, 3.75, 6.0, 0.3)),
    plain("claude-haiku-4-5", row(1.0, 5.0, 1.25, 2.0, 0.1)),
];

/// Web search: $10 per 1,000 searches. Web fetch costs nothing beyond its tokens.
const WEB_SEARCH_USD: f64 = 10.0 / 1000.0;
/// `"inference_geo": "us"`: 1.1x on every token price.
const US_GEO_MULTIPLIER: f64 = 1.1;
/// The Batch API: half price on every token category.
const BATCH_MULTIPLIER: f64 = 0.5;

/// The price table's key for a model id: lowercased, without a context suffix (`[1m]`) or a snapshot date, and
/// an old `-0` alias folded onto its model.
pub fn price_key(model: Option<&str>) -> Option<String> {
    let mut id = js::trim(model?).to_lowercase();
    if id.is_empty() {
        return None;
    }
    if let Some(bracket) = id.find('[').filter(|at| *at > 0) {
        id.truncate(bracket);
    }
    if let Some((head, date)) = id.rsplit_once('-')
        && date.len() == 8
        && date.bytes().all(|b| b.is_ascii_digit())
    {
        id.truncate(head.len());
    }
    if let Some(head) = id.strip_suffix("-latest") {
        id.truncate(head.len());
    }
    Some(match id.as_str() {
        "claude-opus-4-0" => "claude-opus-4".into(),
        "claude-sonnet-4-0" => "claude-sonnet-4".into(),
        _ => id,
    })
}

fn find_price(key: &str) -> Option<&'static ModelPrice> {
    PRICES.iter().find(|p| p.model == key)
}

/// Whether the table can price this model id.
pub fn has_price(model: Option<&str>) -> bool {
    price_key(model).is_some_and(|key| find_price(&key).is_some())
}

/// A non-negative finite count, else 0.
fn count(v: &Value) -> f64 {
    v.as_f64().filter(|x| *x > 0.0).unwrap_or(0.0)
}

/// Why a reply has no list price.
#[derive(Clone, Debug, PartialEq)]
pub struct Unpriced {
    pub model: String,
    pub reason: &'static str,
}

/// Price one reply's usage block: US cents, unrounded, since a reply on a cheap model costs a fraction of one.
pub fn price_usage(model: Option<&str>, usage: &Value) -> Result<f64, Unpriced> {
    let unpriced = |reason| {
        let shown = model.map(js::trim).filter(|m| !m.is_empty()).unwrap_or("(no model)");
        Unpriced { model: shown.to_string(), reason }
    };
    let Some(row) = price_key(model).and_then(|key| find_price(&key)) else {
        return Err(unpriced("no price for this model"));
    };
    let tokens = token_counts(usage);
    let mut price = match row.long_context {
        Some((over, long)) if tokens.prompt > over => long,
        _ => row.price,
    };
    if usage["speed"] == "fast" {
        let Some(fast) = row.fast else { return Err(unpriced("no fast-mode price for this model")) };
        price = fast_row(fast, price, row.price.input);
    }
    let mut multiplier = 1.0;
    if usage["inference_geo"] == "us" {
        multiplier *= US_GEO_MULTIPLIER;
    }
    if usage["service_tier"] == "batch" {
        multiplier *= BATCH_MULTIPLIER;
    } else if usage["service_tier"] == "priority" {
        return Err(unpriced("Priority Tier is not priced"));
    }
    Ok((token_usd(&tokens, &price) * multiplier + search_usd(usage)) * 100.0)
}

struct Tokens {
    input: f64,
    output: f64,
    read: f64,
    write_5m: f64,
    write_1h: f64,
    prompt: f64,
}

fn token_counts(usage: &Value) -> Tokens {
    let input = count(&usage["input_tokens"]);
    let output = count(&usage["output_tokens"]);
    let read = count(&usage["cache_read_input_tokens"]);
    let split = &usage["cache_creation"];
    let write_1h = count(&split["ephemeral_1h_input_tokens"]);
    let write_5m_split = count(&split["ephemeral_5m_input_tokens"]);
    let write_total = count(&usage["cache_creation_input_tokens"]);
    // What the split does not account for is at the 5-minute rate, the default TTL.
    let write_5m = write_5m_split + (write_total - write_5m_split - write_1h).max(0.0);
    Tokens { input, output, read, write_5m, write_1h, prompt: input + read + write_5m + write_1h }
}

/// Fast mode replaces the base input and output prices; the cache multipliers apply on top of the fast input one.
fn fast_row((input, output): (f64, f64), base: PriceRow, base_input: f64) -> PriceRow {
    let scale = input / base_input;
    row(input, output, base.cache_write_5m * scale, base.cache_write_1h * scale, base.cache_read * scale)
}

fn token_usd(t: &Tokens, price: &PriceRow) -> f64 {
    (t.input * price.input
        + t.output * price.output
        + t.read * price.cache_read
        + t.write_5m * price.cache_write_5m
        + t.write_1h * price.cache_write_1h)
        / 1_000_000.0
}

fn search_usd(usage: &Value) -> f64 {
    count(&usage["server_tool_use"]["web_search_requests"]) * WEB_SEARCH_USD
}

/// The dearest rate of each category over every row and its long-context and fast variants.
fn max_price() -> PriceRow {
    let mut max = row(0.0, 0.0, 0.0, 0.0, 0.0);
    let mut fold = |p: PriceRow| {
        max.input = max.input.max(p.input);
        max.output = max.output.max(p.output);
        max.cache_write_5m = max.cache_write_5m.max(p.cache_write_5m);
        max.cache_write_1h = max.cache_write_1h.max(p.cache_write_1h);
        max.cache_read = max.cache_read.max(p.cache_read);
    };
    for model in PRICES {
        for price in std::iter::once(model.price).chain(model.long_context.map(|(_, long)| long)) {
            fold(price);
            if let Some(fast) = model.fast {
                fold(fast_row(fast, price, model.price.input));
            }
        }
    }
    max
}

/// What a reply costs against a weekly key limit, in millionths of a dollar.
#[derive(Clone, Debug, PartialEq)]
pub struct LimitCost {
    pub micro: f64,
    /// Why there was no list price, when the reply was charged at the dearest rates.
    pub unpriced: Option<Unpriced>,
}

/// The list price where there is one, else the dearest rates the table knows: the caller's own request can pick
/// Priority Tier or fast mode, and a limit must not read those as free.
pub fn limit_cost(model: Option<&str>, usage: &Value) -> LimitCost {
    let (usd, unpriced) = match price_usage(model, usage) {
        Ok(cents) => (cents / 100.0, None),
        Err(unpriced) => {
            let geo = if usage["inference_geo"] == "us" { US_GEO_MULTIPLIER } else { 1.0 };
            (token_usd(&token_counts(usage), &max_price()) * geo + search_usd(usage), Some(unpriced))
        }
    };
    LimitCost { micro: js::round(usd * 1_000_000.0), unpriced }
}

pub fn limit_cost_micro(model: Option<&str>, usage: &Value) -> f64 {
    limit_cost(model, usage).micro
}

#[cfg(test)]
mod tests;
