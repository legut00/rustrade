use crate::domain::market::point_in_time::candle_available_at;
use crate::domain::market::timeframe::Timeframe;
use crate::domain::performance::stats::Stats;
use crate::domain::ports::MarketDataService;
use crate::domain::repositories::CandleRepository;
use crate::domain::trading::types::{Candle, MarketEvent};
use anyhow::{Result, bail};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

/// Size of the candles, taken from the smallest gap between two candles of one symbol.
/// `None` when there are too few candles or the gap is not a known timeframe.
pub(crate) fn candle_timeframe(bars: &[Candle]) -> Option<Timeframe> {
    let gap_ms = smallest_gap_ms(bars)?;
    Timeframe::all()
        .into_iter()
        .find(|timeframe| timeframe.to_seconds() * 1000 == gap_ms)
}

fn smallest_gap_ms(bars: &[Candle]) -> Option<i64> {
    let mut previous: HashMap<&str, i64> = HashMap::new();
    bars.iter()
        .filter_map(|bar| {
            previous
                .insert(&bar.symbol, bar.timestamp)
                .map(|last| bar.timestamp - last)
        })
        .filter(|gap| *gap > 0)
        .min()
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

/// Time in milliseconds after which a bar is complete: the size of the candles, or the
/// smallest gap between them when it is not a known timeframe.
pub(crate) fn bar_duration_ms(bars: &[Candle], default: Timeframe) -> i64 {
    smallest_gap_ms(bars).unwrap_or(default.to_seconds() * 1000)
}

/// Current time of a backtest. Shared by everything the analyst can read, so that no data
/// source returns a candle that had not closed yet.
#[derive(Debug, Clone)]
pub struct BacktestClock {
    now: Arc<AtomicI64>,
    bar_ms: i64,
}

impl BacktestClock {
    pub fn new(bar_ms: i64) -> Self {
        Self {
            now: Arc::new(AtomicI64::new(i64::MIN)),
            bar_ms,
        }
    }

    pub fn advance_to(&self, now: i64) {
        self.now.fetch_max(now, Ordering::SeqCst);
    }

    pub fn available_at(&self, bar: &Candle) -> i64 {
        bar.timestamp + self.bar_ms
    }

    fn now(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

/// Market data as it was at the time of the backtest: no live prices, no unfinished candles.
pub struct PointInTimeMarketData {
    inner: Arc<dyn MarketDataService>,
    clock: BacktestClock,
}

impl PointInTimeMarketData {
    pub fn new(inner: Arc<dyn MarketDataService>, clock: BacktestClock) -> Self {
        Self { inner, clock }
    }
}

#[async_trait]
impl MarketDataService for PointInTimeMarketData {
    async fn subscribe(&self, _: Vec<String>) -> Result<tokio::sync::mpsc::Receiver<MarketEvent>> {
        bail!("Live prices are not available in a backtest")
    }

    async fn get_top_movers(&self) -> Result<Vec<String>> {
        bail!("Live prices are not available in a backtest")
    }

    async fn get_tradable_assets(&self) -> Result<Vec<String>> {
        self.inner.get_tradable_assets().await
    }

    async fn get_prices(&self, _: Vec<String>) -> Result<HashMap<String, Decimal>> {
        bail!("Live prices are not available in a backtest")
    }

    async fn get_historical_bars(
        &self,
        symbol: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        timeframe: &str,
    ) -> Result<Vec<Candle>> {
        let candle_size: Timeframe = timeframe.parse()?;
        let mut bars = self
            .inner
            .get_historical_bars(symbol, start, end, timeframe)
            .await?;
        let now = self.clock.now();
        bars.retain(|bar| candle_available_at(bar.timestamp, candle_size) <= now);
        Ok(bars)
    }
}

/// Candles of the backtest that have already closed.
pub struct InMemoryCandleRepository {
    candles: Mutex<Vec<Candle>>,
    clock: BacktestClock,
}

impl InMemoryCandleRepository {
    pub fn new(candles: Vec<Candle>, clock: BacktestClock) -> Self {
        Self {
            candles: Mutex::new(candles),
            clock,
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
            .filter(|c| self.clock.available_at(c) <= self.clock.now())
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
            .rfind(|c| c.symbol == symbol && self.clock.available_at(c) <= self.clock.now())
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

    #[tokio::test]
    async fn candles_that_have_not_closed_cannot_be_read() {
        let hour = 3_600_000;
        let bars: Vec<_> = (0..5).map(|i| bar("BTC/USD", i * hour, dec!(1))).collect();
        let clock = BacktestClock::new(hour);
        let repository = InMemoryCandleRepository::new(bars, clock.clone());
        let known = async || {
            repository
                .get_range("BTC/USD", 0, i64::MAX)
                .await
                .unwrap()
                .len()
        };
        assert_eq!(known().await, 0);
        clock.advance_to(3 * hour - 1);
        assert_eq!(known().await, 2);
        clock.advance_to(3 * hour);
        assert_eq!(known().await, 3);
        assert_eq!(
            repository.get_latest_timestamp("BTC/USD").await.unwrap(),
            Some(2 * hour)
        );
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
