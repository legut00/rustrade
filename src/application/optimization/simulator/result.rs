use crate::domain::market::source_divergence::SourceCheck;
use crate::domain::performance::metrics::PerformanceMetrics;
use crate::domain::trading::types::{Order, Trade};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Agreement between the source of the signals and the execution venue.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SourceAudit {
    /// Signal candles checked against the venue.
    pub checked: usize,
    /// Candles whose closes differ more than the limit.
    pub diverged: usize,
    /// Candles that the venue does not have.
    pub missing: usize,
    /// Buys discarded for one of those reasons.
    pub discarded_entries: usize,
}

impl SourceAudit {
    pub fn count(&mut self, check: &SourceCheck) {
        self.checked += 1;
        match check {
            SourceCheck::Agree => {}
            SourceCheck::Diverged(_) => self.diverged += 1,
            SourceCheck::Missing => self.missing += 1,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BacktestResult {
    /// Executed orders, with the quantity and price that were really filled.
    pub trades: Vec<Order>,
    /// Realized trades, net of fees. Each sell closes one at the average entry price.
    pub closed_trades: Vec<Trade>,
    /// Commissions paid by all the fills.
    pub total_fees: Decimal,
    pub initial_equity: Decimal,
    /// Cash plus open positions valued at the last close.
    pub final_equity: Decimal,
    pub total_return_pct: Decimal,
    pub buy_and_hold_return_pct: Decimal,
    /// Largest fall of equity from a previous peak at any bar close, as a positive percentage.
    pub max_drawdown_pct: Decimal,
    /// (milliseconds, equity): the initial capital and the closing equity of each UTC day.
    pub daily_equity: Vec<(i64, Decimal)>,
    /// Daily observations per year: 365 for crypto, 252 for stocks.
    pub periods_per_year: f64,
    /// `None` when signals and orders use the same prices.
    pub source_audit: Option<SourceAudit>,
    pub alpha: f64,
    pub beta: f64,
    pub benchmark_correlation: f64,
}

impl BacktestResult {
    /// Risk and trade statistics from the equity curve, open positions included.
    pub fn metrics(&self) -> PerformanceMetrics {
        PerformanceMetrics::calculate_from_equity_curve(
            &self.closed_trades,
            &self.daily_equity,
            self.periods_per_year,
            None,
        )
    }
}
