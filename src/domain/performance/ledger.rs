//! Backtest accounting: one source of truth for cash, positions, realized trades and equity.

use crate::domain::trading::types::{OrderSide, Trade};
use anyhow::{Result, bail};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;

const DAY_MS: i64 = 86_400_000;

/// What the venue actually executed.
#[derive(Debug, Clone, PartialEq)]
pub struct Fill {
    pub order_id: String,
    pub symbol: String,
    pub side: OrderSide,
    pub quantity: Decimal,
    pub price: Decimal,
    /// Commission and any other cash cost of the fill.
    pub fee: Decimal,
    /// Milliseconds since the epoch.
    pub timestamp: i64,
}

#[derive(Debug, Clone)]
struct OpenPosition {
    quantity: Decimal,
    /// Value paid for the open quantity, without fees.
    cost: Decimal,
    /// Entry fees not yet assigned to a closed trade.
    fees: Decimal,
    opened_at: i64,
}

/// Long-only ledger. Every sell closes a trade at the average entry price of the position,
/// net of its share of the entry fees and of its own exit fee.
#[derive(Debug, Clone)]
pub struct Ledger {
    cash: Decimal,
    positions: BTreeMap<String, OpenPosition>,
    closed_trades: Vec<Trade>,
    total_fees: Decimal,
}

impl Ledger {
    pub fn new(cash: Decimal) -> Self {
        Self {
            cash,
            positions: BTreeMap::new(),
            closed_trades: Vec::new(),
            total_fees: Decimal::ZERO,
        }
    }

    pub fn cash(&self) -> Decimal {
        self.cash
    }

    pub fn total_fees(&self) -> Decimal {
        self.total_fees
    }

    pub fn closed_trades(&self) -> &[Trade] {
        &self.closed_trades
    }

    pub fn into_closed_trades(self) -> Vec<Trade> {
        self.closed_trades
    }

    /// Record a fill. Fails on a non-positive quantity or on selling more than is held.
    pub fn apply(&mut self, fill: &Fill) -> Result<()> {
        if fill.quantity <= Decimal::ZERO {
            bail!("Fill {} has quantity {}", fill.order_id, fill.quantity);
        }
        let value = fill.price * fill.quantity;
        match fill.side {
            OrderSide::Buy => {
                self.cash -= value + fill.fee;
                let position = self
                    .positions
                    .entry(fill.symbol.clone())
                    .or_insert_with(|| OpenPosition {
                        quantity: Decimal::ZERO,
                        cost: Decimal::ZERO,
                        fees: Decimal::ZERO,
                        opened_at: fill.timestamp,
                    });
                position.quantity += fill.quantity;
                position.cost += value;
                position.fees += fill.fee;
            }
            OrderSide::Sell => self.close(fill, value)?,
        }
        self.total_fees += fill.fee;
        Ok(())
    }

    fn close(&mut self, fill: &Fill, value: Decimal) -> Result<()> {
        let held = self
            .positions
            .get(&fill.symbol)
            .map_or(Decimal::ZERO, |position| position.quantity);
        if fill.quantity > held {
            bail!(
                "Fill {} sells {} {} but only {} is held",
                fill.order_id,
                fill.quantity,
                fill.symbol,
                held
            );
        }
        let Some(position) = self.positions.get_mut(&fill.symbol) else {
            bail!(
                "Fill {} sells {} without a position",
                fill.order_id,
                fill.symbol
            );
        };

        let entry_price = position.cost / position.quantity;
        let (cost, entry_fees) = if fill.quantity == held {
            (position.cost, position.fees)
        } else {
            (
                entry_price * fill.quantity,
                position.fees * fill.quantity / position.quantity,
            )
        };
        self.cash += value - fill.fee;
        self.closed_trades.push(Trade {
            id: fill.order_id.clone(),
            symbol: fill.symbol.clone(),
            side: OrderSide::Buy,
            entry_price,
            exit_price: Some(fill.price),
            quantity: fill.quantity,
            pnl: value - fill.fee - cost - entry_fees,
            entry_timestamp: position.opened_at,
            exit_timestamp: Some(fill.timestamp),
            strategy_used: None,
            regime_detected: None,
            entry_reason: None,
            exit_reason: None,
            slippage: None,
            fees: entry_fees + fill.fee,
        });
        if fill.quantity == held {
            self.positions.remove(&fill.symbol);
        } else {
            position.quantity -= fill.quantity;
            position.cost -= cost;
            position.fees -= entry_fees;
        }
        Ok(())
    }

    /// Cash plus open positions at the given prices. A held symbol without a price is an
    /// error: valuing it at cost would hide losses.
    pub fn equity(&self, prices: &BTreeMap<String, Decimal>) -> Result<Decimal> {
        let mut equity = self.cash;
        for (symbol, position) in &self.positions {
            let Some(price) = prices.get(symbol) else {
                bail!("No price to value the open position in {symbol}");
            };
            equity += position.quantity * price;
        }
        Ok(equity)
    }
}

/// Equity marked at every bar: drawdown uses all marks, returns use the last one of each
/// UTC day.
#[derive(Debug, Clone)]
pub struct EquityCurve {
    peak: Decimal,
    max_drawdown_pct: Decimal,
    daily: Vec<(i64, Decimal)>,
    last_day: Option<i64>,
}

impl EquityCurve {
    /// Start with the initial capital, before the first bar closes.
    pub fn new(timestamp: i64, initial_equity: Decimal) -> Self {
        Self {
            peak: initial_equity,
            max_drawdown_pct: Decimal::ZERO,
            daily: vec![(timestamp, initial_equity)],
            last_day: None,
        }
    }

    pub fn record(&mut self, timestamp: i64, equity: Decimal) {
        self.peak = self.peak.max(equity);
        if self.peak > Decimal::ZERO {
            let drawdown = (self.peak - equity) / self.peak * dec!(100);
            self.max_drawdown_pct = self.max_drawdown_pct.max(drawdown);
        }

        let day = timestamp.div_euclid(DAY_MS);
        match self.daily.last_mut() {
            Some(last) if self.last_day == Some(day) => *last = (timestamp, equity),
            _ => self.daily.push((timestamp, equity)),
        }
        self.last_day = Some(day);
    }

    /// Largest fall from a previous peak, as a positive percentage.
    pub fn max_drawdown_pct(&self) -> Decimal {
        self.max_drawdown_pct
    }

    /// Initial capital followed by the closing equity of each UTC day (milliseconds).
    pub fn into_daily(self) -> Vec<(i64, Decimal)> {
        self.daily
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(side: OrderSide, quantity: Decimal, price: Decimal, fee: Decimal, ts: i64) -> Fill {
        Fill {
            order_id: format!("o{ts}"),
            symbol: "BTC/USD".to_string(),
            side,
            quantity,
            price,
            fee,
            timestamp: ts,
        }
    }

    fn price(value: Decimal) -> BTreeMap<String, Decimal> {
        BTreeMap::from([("BTC/USD".to_string(), value)])
    }

    /// Two buys and one sell at 0.25%, computed by hand:
    /// - buy 1 @ 10,000: pays 10,000 + 25
    /// - buy 3 @ 12,000: pays 36,000 + 90; average entry 46,000 / 4 = 11,500
    /// - sell 4 @ 11,800: receives 47,200 - 118
    ///
    /// Profit = 47,082 - 46,115 = 967. Pairing the sell with the last buy only would
    /// report a loss of 800.
    #[test]
    fn several_buys_closed_by_one_sell_match_the_hand_calculation() {
        let mut ledger = Ledger::new(dec!(100_000));
        for f in [
            fill(OrderSide::Buy, dec!(1), dec!(10_000), dec!(25), 1),
            fill(OrderSide::Buy, dec!(3), dec!(12_000), dec!(90), 2),
        ] {
            ledger.apply(&f).unwrap();
        }
        assert_eq!(ledger.cash(), dec!(53_885));
        assert_eq!(ledger.equity(&price(dec!(11_000))).unwrap(), dec!(97_885));

        ledger
            .apply(&fill(OrderSide::Sell, dec!(4), dec!(11_800), dec!(118), 3))
            .unwrap();
        assert_eq!(ledger.cash(), dec!(100_967));
        assert_eq!(ledger.total_fees(), dec!(233));

        let trade = &ledger.closed_trades()[0];
        assert_eq!(trade.entry_price, dec!(11_500));
        assert_eq!(trade.pnl, dec!(967));
        assert_eq!(trade.fees, dec!(233));
        assert_eq!((trade.entry_timestamp, trade.exit_timestamp), (1, Some(3)));
    }

    #[test]
    fn a_partial_sell_keeps_its_share_of_cost_and_fees_open() {
        let mut ledger = Ledger::new(dec!(1_000));
        ledger
            .apply(&fill(OrderSide::Buy, dec!(4), dec!(100), dec!(4), 1))
            .unwrap();
        ledger
            .apply(&fill(OrderSide::Sell, dec!(1), dec!(110), dec!(1), 2))
            .unwrap();
        ledger
            .apply(&fill(OrderSide::Sell, dec!(3), dec!(90), dec!(1), 3))
            .unwrap();

        let pnl: Vec<_> = ledger.closed_trades().iter().map(|t| t.pnl).collect();
        assert_eq!(pnl, [dec!(8), dec!(-34)]);
        assert_eq!(ledger.cash(), dec!(974)); // 1,000 + 8 - 34
    }

    #[test]
    fn selling_more_than_held_and_unpriced_positions_are_errors() {
        let mut ledger = Ledger::new(dec!(1_000));
        ledger
            .apply(&fill(OrderSide::Buy, dec!(1), dec!(100), dec!(0), 1))
            .unwrap();
        assert!(
            ledger
                .apply(&fill(OrderSide::Sell, dec!(2), dec!(100), dec!(0), 2))
                .is_err()
        );
        assert!(ledger.equity(&BTreeMap::new()).is_err());
    }

    #[test]
    fn drawdown_uses_every_mark_and_returns_use_daily_closes() {
        let hour = 3_600_000;
        let mut curve = EquityCurve::new(0, dec!(100));
        curve.record(0, dec!(120));
        curve.record(hour, dec!(90)); // 25% below the peak, recovered before the day ends
        curve.record(2 * hour, dec!(110));
        curve.record(DAY_MS, dec!(99));
        assert_eq!(curve.max_drawdown_pct(), dec!(25));
        assert_eq!(
            curve.into_daily(),
            [(0, dec!(100)), (2 * hour, dec!(110)), (DAY_MS, dec!(99))]
        );
    }
}
