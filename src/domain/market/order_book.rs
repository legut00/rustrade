//! Order book snapshots and what it costs to trade against them.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BookLevel {
    pub price: Decimal,
    pub size: Decimal,
}

/// Best prices first on both sides.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderBook {
    pub bids: Vec<BookLevel>,
    pub asks: Vec<BookLevel>,
}

impl OrderBook {
    /// Sorts the levels and drops the empty ones. `None` when a side is empty or the best
    /// bid is not below the best ask.
    pub fn new(mut bids: Vec<BookLevel>, mut asks: Vec<BookLevel>) -> Option<Self> {
        for side in [&mut bids, &mut asks] {
            side.retain(|l| l.price > Decimal::ZERO && l.size > Decimal::ZERO);
        }
        bids.sort_by_key(|l| std::cmp::Reverse(l.price));
        asks.sort_by_key(|l| l.price);
        (bids.first()?.price < asks.first()?.price).then_some(Self { bids, asks })
    }

    pub fn mid(&self) -> Decimal {
        (self.bids[0].price + self.asks[0].price) / dec!(2)
    }

    pub fn spread_bps(&self) -> Decimal {
        (self.asks[0].price - self.bids[0].price) / self.mid() * dec!(10000)
    }

    /// Cost of buying `notional` at market over the mid price, in basis points. `None` when
    /// the book is not deep enough.
    pub fn buy_cost_bps(&self, notional: Decimal) -> Option<Decimal> {
        let average = average_price(&self.asks, notional)?;
        Some((average / self.mid() - Decimal::ONE) * dec!(10000))
    }

    /// Cost of selling `notional` at market under the mid price, in basis points.
    pub fn sell_cost_bps(&self, notional: Decimal) -> Option<Decimal> {
        let average = average_price(&self.bids, notional)?;
        Some((Decimal::ONE - average / self.mid()) * dec!(10000))
    }

    /// Value offered on each side, (bids, asks), within `bps` of the mid price.
    pub fn depth_within(&self, bps: Decimal) -> (Decimal, Decimal) {
        let mid = self.mid();
        let reach = mid * bps / dec!(10000);
        let value = |side: &[BookLevel]| -> Decimal {
            side.iter()
                .filter(|l| (l.price - mid).abs() <= reach)
                .map(|l| l.price * l.size)
                .sum()
        };
        (value(&self.bids), value(&self.asks))
    }
}

/// Average price of an order worth `notional` that walks the levels in order.
fn average_price(levels: &[BookLevel], notional: Decimal) -> Option<Decimal> {
    if notional <= Decimal::ZERO {
        return None;
    }
    let mut left = notional;
    let mut quantity = Decimal::ZERO;
    for level in levels {
        let taken = left.min(level.price * level.size);
        quantity += taken / level.price;
        left -= taken;
        if left.is_zero() {
            return Some(notional / quantity);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(price: Decimal, size: Decimal) -> BookLevel {
        BookLevel { price, size }
    }

    fn book() -> OrderBook {
        OrderBook::new(
            vec![level(dec!(98), dec!(10)), level(dec!(99), dec!(1))],
            vec![
                level(dec!(125), dec!(10)),
                level(dec!(101), dec!(1)),
                level(dec!(100.5), dec!(0)),
            ],
        )
        .unwrap()
    }

    #[test]
    fn costs_walk_the_levels() {
        let book = book();
        assert_eq!(book.mid(), dec!(100));
        assert_eq!(book.spread_bps(), dec!(200));
        assert_eq!(book.buy_cost_bps(dec!(101)).unwrap().round_dp(6), dec!(100));
        // 101 at 101 and 125 at 125: two units for 226, 113 each.
        assert_eq!(
            book.buy_cost_bps(dec!(226)).unwrap().round_dp(6),
            dec!(1300)
        );
        assert_eq!(book.sell_cost_bps(dec!(99)).unwrap().round_dp(6), dec!(100));
        assert_eq!(book.buy_cost_bps(dec!(100000)), None);
        assert_eq!(book.depth_within(dec!(150)), (dec!(99), dec!(101)));
    }

    #[test]
    fn a_crossed_or_empty_book_is_rejected() {
        let one = |price| vec![level(price, dec!(1))];
        assert!(OrderBook::new(one(dec!(100)), one(dec!(100))).is_none());
        assert!(OrderBook::new(vec![], one(dec!(100))).is_none());
    }
}
