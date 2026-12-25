//! Data with the time at which it could first be known, so a backtest cannot read the future.

use crate::domain::market::timeframe::Timeframe;
use anyhow::{Result, bail};

/// A value together with where it came from and when it became known. Times in milliseconds.
#[derive(Debug, Clone, PartialEq)]
pub struct Stamped<T> {
    /// When the event happened. For a candle, its opening time.
    pub event_time: i64,
    /// First moment at which a decision may use the value. For a candle, its close.
    pub available_at: i64,
    pub source: String,
    pub value: T,
}

/// Time at which the candle opening at `open_ms` is complete.
pub fn candle_available_at(open_ms: i64, timeframe: Timeframe) -> i64 {
    open_ms + timeframe.to_seconds() * 1000
}

/// Values in the order in which they became known.
#[derive(Debug, Clone)]
pub struct PointInTimeSeries<T> {
    items: Vec<Stamped<T>>,
}

impl<T> PointInTimeSeries<T> {
    /// Fails when a value claims to be known before its own event.
    pub fn new(mut items: Vec<Stamped<T>>) -> Result<Self> {
        if let Some(bad) = items.iter().find(|i| i.available_at < i.event_time) {
            bail!(
                "{} value of {} claims to be available before it happened, at {}",
                bad.source,
                bad.event_time,
                bad.available_at
            );
        }
        items.sort_by_key(|i| (i.available_at, i.event_time));
        Ok(Self { items })
    }

    /// Everything known at `now`, oldest first.
    pub fn as_of(&self, now: i64) -> &[Stamped<T>] {
        &self.items[..self.items.partition_point(|i| i.available_at <= now)]
    }

    /// What became known after `last` and up to `now`.
    pub fn between(&self, last: i64, now: i64) -> &[Stamped<T>] {
        let known = self.as_of(now);
        &known[known.partition_point(|i| i.available_at <= last)..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamped(event_time: i64, available_at: i64) -> Stamped<&'static str> {
        Stamped {
            event_time,
            available_at,
            source: "test".to_string(),
            value: "x",
        }
    }

    #[test]
    fn a_value_is_hidden_until_it_becomes_available() {
        // A daily figure for day 0 published on day 2, after the one for day 1.
        let series =
            PointInTimeSeries::new(vec![stamped(0, 200), stamped(100, 150), stamped(200, 300)])
                .unwrap();
        let events = |now| -> Vec<i64> { series.as_of(now).iter().map(|i| i.event_time).collect() };
        assert_eq!(events(149), Vec::<i64>::new());
        assert_eq!(events(150), vec![100]);
        assert_eq!(events(299), vec![100, 0]);
        assert_eq!(events(300), vec![100, 0, 200]);
        assert_eq!(series.between(150, 300).len(), 2);
    }

    #[test]
    fn a_value_from_the_future_is_rejected() {
        let error = PointInTimeSeries::new(vec![stamped(100, 99)]).unwrap_err();
        assert!(error.to_string().contains("before it happened"), "{error}");
    }

    #[test]
    fn a_candle_is_known_at_its_close() {
        assert_eq!(candle_available_at(0, Timeframe::FifteenMin), 900_000);
    }
}
