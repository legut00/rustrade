//! Checks on historical candles before using them: missing candles and disagreement
//! between two sources.

use crate::domain::market::timeframe::Timeframe;
use crate::domain::trading::types::Candle;
use anyhow::{Result, bail};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::HashMap;

/// Consecutive missing candles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    /// Opening time of the first missing candle, in milliseconds.
    pub from: i64,
    pub missing: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Coverage {
    pub present: usize,
    pub expected: usize,
    pub gaps: Vec<Gap>,
}

impl Coverage {
    /// Compare candles, sorted by time, with a full 24/7 calendar between the first and the
    /// last one. Fails on repeated, unsorted or misaligned candles.
    pub fn measure(candles: &[Candle], timeframe: Timeframe) -> Result<Self> {
        let step = timeframe.to_seconds() * 1000;
        if let Some(bad) = candles.iter().find(|c| c.timestamp % step != 0) {
            bail!("{} candle at {} is misaligned", timeframe, bad.timestamp);
        }
        let mut gaps = Vec::new();
        for pair in candles.windows(2) {
            let distance = pair[1].timestamp - pair[0].timestamp;
            if distance <= 0 {
                bail!(
                    "{} candle at {} is repeated or out of order",
                    timeframe,
                    pair[1].timestamp
                );
            }
            if distance > step {
                gaps.push(Gap {
                    from: pair[0].timestamp + step,
                    missing: usize::try_from(distance / step - 1)?,
                });
            }
        }
        let missing: usize = gaps.iter().map(|g| g.missing).sum();
        Ok(Self {
            present: candles.len(),
            expected: candles.len() + missing,
            gaps,
        })
    }

    pub fn missing(&self) -> usize {
        self.expected - self.present
    }

    pub fn missing_pct(&self) -> f64 {
        if self.expected == 0 {
            return 0.0;
        }
        self.missing() as f64 / self.expected as f64 * 100.0
    }
}

/// Absolute differences between the closes of two sources, in percent.
#[derive(Debug, Clone, PartialEq)]
pub struct CloseDifference {
    /// Candles present in both sources.
    pub compared: usize,
    pub median_pct: f64,
    pub p95_pct: f64,
    pub max_pct: f64,
    /// Fraction of the compared candles, in percent, above `limit`.
    pub above_limit_pct: f64,
}

impl CloseDifference {
    /// `None` when the sources share no candle. `limit` is a fraction of the reference close.
    pub fn measure(candles: &[Candle], reference: &[Candle], limit: Decimal) -> Option<Self> {
        let closes: HashMap<i64, Decimal> =
            reference.iter().map(|c| (c.timestamp, c.close)).collect();
        let mut differences: Vec<Decimal> = candles
            .iter()
            .filter_map(|c| {
                let close = closes.get(&c.timestamp).filter(|p| !p.is_zero())?;
                Some(((c.close - close) / close).abs())
            })
            .collect();
        differences.sort();
        let count = differences.len();
        let above = count - differences.partition_point(|d| *d <= limit);
        // Nearest-rank percentile.
        let percentile = |p: usize| {
            let rank = (count * p).div_ceil(100).max(1);
            differences
                .get(rank - 1)
                .and_then(|d| (d * Decimal::ONE_HUNDRED).to_f64())
        };
        Some(Self {
            compared: count,
            median_pct: percentile(50)?,
            p95_pct: percentile(95)?,
            max_pct: percentile(100)?,
            above_limit_pct: above as f64 / count as f64 * 100.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn candle(index: i64, close: Decimal) -> Candle {
        Candle {
            symbol: "BTC/USD".to_string(),
            open: close,
            high: close,
            low: close,
            close,
            volume: Decimal::ONE,
            timestamp: index * 900_000,
        }
    }

    #[test]
    fn missing_candles_are_counted_and_located() {
        let candles: Vec<_> = [0, 1, 4, 5, 7]
            .map(|i| candle(i, dec!(1)))
            .into_iter()
            .collect();
        let coverage = Coverage::measure(&candles, Timeframe::FifteenMin).unwrap();
        assert_eq!((coverage.present, coverage.expected), (5, 8));
        assert_eq!(
            coverage.gaps,
            vec![
                Gap {
                    from: 2 * 900_000,
                    missing: 2
                },
                Gap {
                    from: 6 * 900_000,
                    missing: 1
                }
            ]
        );
        assert!((coverage.missing_pct() - 37.5).abs() < 1e-9);
    }

    #[test]
    fn repeated_or_misaligned_candles_are_errors() {
        let repeated = [candle(1, dec!(1)), candle(1, dec!(1))];
        assert!(Coverage::measure(&repeated, Timeframe::FifteenMin).is_err());
        assert!(Coverage::measure(&[candle(1, dec!(1))], Timeframe::OneHour).is_err());
    }

    #[test]
    fn closes_are_compared_only_where_both_sources_have_a_candle() {
        let reference: Vec<_> = (0..20).map(|i| candle(i, dec!(100))).collect();
        let mut other = reference.clone();
        other[3].close = dec!(101);
        other.push(candle(50, dec!(500)));
        let difference = CloseDifference::measure(&other, &reference, dec!(0.005)).unwrap();
        assert_eq!(difference.compared, 20);
        assert_eq!((difference.median_pct, difference.p95_pct), (0.0, 0.0));
        assert_eq!((difference.max_pct, difference.above_limit_pct), (1.0, 5.0));
        assert_eq!(CloseDifference::measure(&other, &[], dec!(0.005)), None);
    }
}
