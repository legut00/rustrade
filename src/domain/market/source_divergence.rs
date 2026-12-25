//! Comparison of the price that produces the signals with the price of the venue that executes.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;

/// Largest difference tolerated between both sources, as a fraction of the execution price.
pub const MAX_SOURCE_DIVERGENCE: Decimal = dec!(0.005);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SourceCheck {
    Agree,
    /// The prices differ by this fraction, above the limit.
    Diverged(Decimal),
    /// The execution venue has no usable price for the same moment.
    Missing,
}

impl SourceCheck {
    /// Compare two prices of the same moment. `None` when the venue has none.
    pub fn compare(signal: Decimal, execution: Option<Decimal>) -> Self {
        match execution {
            Some(price) if price > Decimal::ZERO => {
                let difference = ((signal - price) / price).abs();
                if difference > MAX_SOURCE_DIVERGENCE {
                    Self::Diverged(difference)
                } else {
                    Self::Agree
                }
            }
            _ => Self::Missing,
        }
    }

    /// New positions need both sources to agree. Exits are always allowed.
    pub fn allows_entry(&self) -> bool {
        matches!(self, Self::Agree)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_need_both_sources_within_half_a_percent() {
        let check = |signal| SourceCheck::compare(signal, Some(dec!(100)));
        assert_eq!(check(dec!(100.5)), SourceCheck::Agree);
        assert_eq!(check(dec!(99.5)), SourceCheck::Agree);
        assert_eq!(check(dec!(100.51)), SourceCheck::Diverged(dec!(0.0051)));
        assert!(!check(dec!(99.4)).allows_entry());
        assert_eq!(SourceCheck::compare(dec!(100), None), SourceCheck::Missing);
        assert_eq!(
            SourceCheck::compare(dec!(100), Some(Decimal::ZERO)),
            SourceCheck::Missing
        );
    }
}
