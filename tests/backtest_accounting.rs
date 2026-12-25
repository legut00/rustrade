//! End-to-end accounting checks: a small backtest whose result can be recomputed by hand.

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use rustrade::application::agents::analyst::AnalystConfig;
use rustrade::application::benchmarking::engine::BenchmarkEngine;
use rustrade::application::optimization::simulator::BacktestResult;
use rustrade::config::{AssetClass, Config, StrategyMode};
use rustrade::domain::ports::MarketDataService;
use rustrade::domain::trading::types::{Candle, MarketEvent, OrderSide};
use std::collections::HashMap;
use std::sync::Arc;

const SYMBOL: &str = "BTC/USD";
const STEP_MS: i64 = 15 * 60_000;
/// 2025-01-01 00:00:00 UTC
const FIRST_BAR_MS: i64 = 1_735_689_600_000;
/// Default costs for Alpaca crypto: 0.25% taker fee and 0.1% slippage.
const FEE: Decimal = dec!(0.0025);
const SLIPPAGE: Decimal = dec!(0.001);

struct FixedBars(Vec<Candle>);

#[async_trait]
impl MarketDataService for FixedBars {
    async fn subscribe(&self, _: Vec<String>) -> Result<tokio::sync::mpsc::Receiver<MarketEvent>> {
        Ok(tokio::sync::mpsc::channel(1).1)
    }
    async fn get_top_movers(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }
    async fn get_tradable_assets(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }
    async fn get_prices(&self, _: Vec<String>) -> Result<HashMap<String, Decimal>> {
        Ok(HashMap::new())
    }
    async fn get_historical_bars(
        &self,
        symbol: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        _timeframe: &str,
    ) -> Result<Vec<Candle>> {
        let range = start.timestamp_millis()..=end.timestamp_millis();
        Ok(self
            .0
            .iter()
            .filter(|c| c.symbol == symbol && range.contains(&c.timestamp))
            .cloned()
            .collect())
    }
}

/// 200 flat bars, a bullish pattern that triggers one buy, then a crash that hits the stop.
/// Every open after the signals differs from the previous close, so filling at the signal
/// price or at the next open gives different results.
fn bars() -> Vec<Candle> {
    let flat = std::iter::repeat_n((dec!(100), dec!(101), dec!(99), dec!(100)), 200);
    let pattern = [
        (dec!(100), dec!(101), dec!(99), dec!(99)),
        (dec!(99), dec!(104), dec!(99), dec!(104)),
        (dec!(104), dec!(108), dec!(103), dec!(108)),
        (dec!(108), dec!(108), dec!(102), dec!(102)),
        (dec!(102), dec!(105), dec!(102), dec!(105)),
        (dec!(106), dec!(107), dec!(103), dec!(104)),
        (dec!(103), dec!(103), dec!(60), dec!(60)),
        (dec!(58), dec!(59), dec!(57), dec!(58)),
        (dec!(58), dec!(59), dec!(57), dec!(58)),
    ];
    flat.chain(pattern)
        .enumerate()
        .map(|(i, (open, high, low, close))| Candle {
            symbol: SYMBOL.to_string(),
            open,
            high,
            low,
            close,
            volume: dec!(1000),
            timestamp: FIRST_BAR_MS + i as i64 * STEP_MS,
        })
        .collect()
}

async fn run(risk_per_trade: Decimal) -> BacktestResult {
    run_with_sources(risk_per_trade, bars(), None).await
}

async fn run_with_sources(
    risk_per_trade: Decimal,
    bars: Vec<Candle>,
    execution: Option<Vec<Candle>>,
) -> BacktestResult {
    let app_config = Config {
        asset_class: AssetClass::Crypto,
        ..Config::from_env().expect("default configuration")
    };
    let mut config = AnalystConfig::from(app_config.clone());
    config.strategy.strategy_mode = StrategyMode::SMC;
    config.strategy.fast_sma_period = 2;
    config.strategy.slow_sma_period = 5;
    config.strategy.rsi_threshold = dec!(100);
    config.strategy.min_profit_ratio = dec!(0);
    config.strategy.profit_target_multiplier = dec!(10);
    config.risk.max_positions = 1;
    config.risk.order_cooldown_seconds = 0;
    config.risk.min_hold_time_minutes = 0;
    config.risk.risk_per_trade_percent = risk_per_trade;
    config.risk.max_position_size_pct = dec!(1);

    let start = DateTime::from_timestamp_millis(FIRST_BAR_MS).unwrap();
    let end = DateTime::from_timestamp_millis(bars.last().unwrap().timestamp).unwrap();
    let mut engine = BenchmarkEngine::new(Arc::new(FixedBars(bars)), app_config);
    if let Some(execution) = execution {
        engine = engine.with_execution_market(Arc::new(FixedBars(execution)));
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        engine.run_single_with_config(SYMBOL, start, end, config, "15Min"),
    )
    .await
    .expect("backtest timed out")
    .expect("backtest failed")
}

/// Cash and holdings after replaying the reported fills with a percentage commission.
fn replay(result: &BacktestResult) -> (Decimal, Decimal) {
    let mut cash = result.initial_equity;
    let mut held = Decimal::ZERO;
    for fill in &result.trades {
        let value = fill.price * fill.quantity;
        match fill.side {
            OrderSide::Buy => {
                cash -= value + value * FEE;
                held += fill.quantity;
            }
            OrderSide::Sell => {
                cash += value - value * FEE;
                held -= fill.quantity;
            }
        }
        assert!(cash >= Decimal::ZERO, "cash went negative: {cash}");
    }
    (cash, held)
}

#[tokio::test]
async fn final_equity_matches_a_replay_with_percentage_commission() {
    let result = run(dec!(0.5)).await;
    assert!(!result.trades.is_empty());

    let (cash, held) = replay(&result);
    let last_close = bars().last().unwrap().close;
    assert_eq!(
        result.final_equity.round_dp(2),
        (cash + held * last_close).round_dp(2)
    );
}

#[tokio::test]
async fn orders_fill_at_the_open_of_the_bar_after_the_signal() {
    let result = run(dec!(0.5)).await;
    let bars = bars();
    for fill in &result.trades {
        let bar = bars
            .iter()
            .find(|b| b.timestamp == fill.timestamp)
            .expect("fill on a known bar");
        let expected = match fill.side {
            OrderSide::Buy => bar.open * (Decimal::ONE + SLIPPAGE),
            OrderSide::Sell => bar.open * (Decimal::ONE - SLIPPAGE),
        };
        assert_eq!(
            fill.price, expected,
            "{:?} at {}",
            fill.side, fill.timestamp
        );
    }
}

#[tokio::test]
async fn an_order_larger_than_the_cash_is_reported_with_its_filled_quantity() {
    // The whole equity is requested, but costs leave no room for it.
    let result = run(dec!(1)).await;
    assert!(!result.trades.is_empty());
    replay(&result); // panics if the reported fills spend more cash than available
}

#[tokio::test]
async fn two_equal_runs_give_the_same_result() {
    let (a, b) = tokio::join!(run(dec!(0.5)), run(dec!(0.5)));
    let fills = |r: &BacktestResult| {
        r.trades
            .iter()
            .map(|t| (t.timestamp, t.side, t.price, t.quantity))
            .collect::<Vec<_>>()
    };
    assert_eq!(fills(&a), fills(&b));
    assert_eq!(a.final_equity, b.final_equity);
}

/// Multiply every price of the bars by `factor`.
fn scaled(factor: Decimal) -> Vec<Candle> {
    bars()
        .into_iter()
        .map(|bar| Candle {
            open: bar.open * factor,
            high: bar.high * factor,
            low: bar.low * factor,
            close: bar.close * factor,
            ..bar
        })
        .collect()
}

#[tokio::test]
async fn decisions_do_not_depend_on_later_candles() {
    let original = run(dec!(0.5)).await;
    let first = original.trades.first().expect("the pattern opens a trade");

    let mut changed = bars();
    for bar in changed
        .iter_mut()
        .filter(|bar| bar.timestamp > first.timestamp)
    {
        bar.open *= dec!(3);
        bar.high *= dec!(3);
        bar.low *= dec!(3);
        bar.close *= dec!(3);
    }
    let other = run_with_sources(dec!(0.5), changed, None).await;
    let same = other.trades.first().expect("the pattern opens a trade");
    assert_eq!(
        (first.timestamp, first.price, first.quantity),
        (same.timestamp, same.price, same.quantity)
    );
    assert_ne!(original.final_equity, other.final_equity);
}

#[tokio::test]
async fn orders_fill_at_the_prices_of_the_execution_source() {
    let factor = dec!(1.003);
    let result = run_with_sources(dec!(0.5), bars(), Some(scaled(factor))).await;
    let buy = result.trades.first().expect("the pattern opens a trade");
    let signal_open = bars()
        .iter()
        .find(|bar| bar.timestamp == buy.timestamp)
        .unwrap()
        .open;
    assert_eq!(buy.price, signal_open * factor * (dec!(1) + SLIPPAGE));
    let audit = result.source_audit.expect("two sources were used");
    // The last candle closes after the last open, so it is never traded.
    assert_eq!(audit.checked, bars().len() - 1);
    assert_eq!((audit.diverged, audit.missing), (0, 0));
}

#[tokio::test]
async fn sources_that_disagree_open_no_position() {
    let result = run_with_sources(dec!(0.5), bars(), Some(scaled(dec!(1.01)))).await;
    assert!(result.trades.is_empty());
    let audit = result.source_audit.expect("two sources were used");
    assert_eq!(audit.diverged, audit.checked);
    assert!(audit.discarded_entries > 0);
}
