use crate::domain::market::timeframe::Timeframe;
use crate::domain::performance::stats::Stats;
use crate::domain::repositories::CandleRepository;
use crate::domain::trading::types::Candle;
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

/// Size of the candles, taken from the smallest gap between two candles of one symbol.
/// `None` when there are too few candles or the gap is not a known timeframe.
pub(crate) fn candle_timeframe(bars: &[Candle]) -> Option<Timeframe> {
    let mut previous: HashMap<&str, i64> = HashMap::new();
    let gap_ms = bars
        .iter()
        .filter_map(|bar| {
            previous
                .insert(&bar.symbol, bar.timestamp)
                .map(|last| bar.timestamp - last)
        })
        .filter(|gap| *gap > 0)
        .min()?;
    Timeframe::all()
        .into_iter()
        .find(|timeframe| timeframe.to_seconds() * 1000 == gap_ms)
}

/// Daily alpha, beta and correlation of an equity curve against benchmark bars.
///
/// Returns are measured between consecutive benchmark days, so a 24/7 equity curve and a
/// stock index are compared over the same intervals. Timestamps are in milliseconds.
pub(crate) fn compare_to_benchmark(
    daily_equity: &[(i64, Decimal)],
    benchmark_bars: &[Candle],
) -> (f64, f64, f64) {
    const DAY_MS: i64 = 86_400_000;
    let equity: BTreeMap<i64, Decimal> = daily_equity
        .iter()
        .map(|(ts, equity)| (ts.div_euclid(DAY_MS), *equity))
        .collect();
    let benchmark: BTreeMap<i64, Decimal> = benchmark_bars
        .iter()
        .map(|bar| (bar.timestamp.div_euclid(DAY_MS), bar.close))
        .collect();
    let (strategy, reference): (Vec<Decimal>, Vec<Decimal>) = benchmark
        .iter()
        .filter_map(|(day, close)| equity.get(day).map(|equity| (*equity, *close)))
        .unzip();

    let (alpha, beta, correlation) = Stats::alpha_beta(
        &Stats::calculate_returns(&strategy),
        &Stats::calculate_returns(&reference),
    );
    (
        alpha.to_f64().unwrap_or(0.0),
        beta.to_f64().unwrap_or(0.0),
        correlation.to_f64().unwrap_or(0.0),
    )
}

// Helper Repository for Simulator
pub struct InMemoryCandleRepository {
    candles: Mutex<Vec<Candle>>,
}

impl InMemoryCandleRepository {
    pub fn new(candles: Vec<Candle>) -> Self {
        Self {
            candles: Mutex::new(candles),
        }
    }
}

#[async_trait]
impl CandleRepository for InMemoryCandleRepository {
    async fn save(&self, _candle: &Candle) -> Result<()> {
        Ok(())
    }

    async fn get_range(&self, symbol: &str, start_ts: i64, end_ts: i64) -> Result<Vec<Candle>> {
        let candles = self
            .candles
            .lock()
            .expect("InMemoryCandleRepository mutex poisoned - concurrent panic");
        Ok(candles
            .iter()
            .filter(|c| c.symbol == symbol && c.timestamp >= start_ts && c.timestamp <= end_ts)
            .cloned()
            .collect())
    }

    async fn get_latest_timestamp(&self, symbol: &str) -> Result<Option<i64>> {
        let candles = self
            .candles
            .lock()
            .expect("InMemoryCandleRepository mutex poisoned - concurrent panic");
        Ok(candles
            .iter()
            .rfind(|c| c.symbol == symbol)
            .map(|c| c.timestamp))
    }

    async fn count_candles(&self, _symbol: &str, _start_ts: i64, _end_ts: i64) -> Result<usize> {
        Ok(0)
    }

    async fn prune(&self, _days_retention: i64) -> Result<u64> {
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn bar(symbol: &str, timestamp: i64, close: Decimal) -> Candle {
        Candle {
            symbol: symbol.to_string(),
            open: close,
            high: close,
            low: close,
            close,
            volume: Decimal::ONE,
            timestamp,
        }
    }

    #[test]
    fn timeframe_comes_from_the_gap_between_candles_of_the_same_symbol() {
        let quarter = 900_000;
        let bars = [
            bar("BTC/USD", 0, dec!(1)),
            bar("ETH/USD", 0, dec!(1)),
            bar("BTC/USD", 3 * quarter, dec!(1)), // two missing candles
            bar("BTC/USD", 4 * quarter, dec!(1)),
        ];
        assert_eq!(candle_timeframe(&bars), Some(Timeframe::FifteenMin));
        assert_eq!(candle_timeframe(&bars[..2]), None);
    }

    #[test]
    fn a_weekend_is_one_interval_when_comparing_with_a_stock_index() {
        let day = 86_400_000;
        // Benchmark closes on days 0, 1 and 4; the strategy doubles its daily moves.
        let benchmark = [
            bar("SPY", 0, dec!(100)),
            bar("SPY", day, dec!(101)),
            bar("SPY", 4 * day, dec!(98.98)), // -2%
            bar("SPY", 5 * day, dec!(98.98)),
        ];
        let equity = [
            (0, dec!(1000)),
            (day, dec!(1020)),
            (2 * day, dec!(500)),
            (3 * day, dec!(2000)),
            (4 * day, dec!(979.2)), // -4% since day 1
            (5 * day, dec!(979.2)),
        ];
        let (alpha, beta, correlation) = compare_to_benchmark(&equity, &benchmark);
        assert!(alpha.abs() < 1e-9, "alpha {alpha}");
        assert!((beta - 2.0).abs() < 1e-9, "beta {beta}");
        assert!(
            (correlation - 1.0).abs() < 1e-9,
            "correlation {correlation}"
        );
    }
}
