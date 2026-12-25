//! Read-only access to the public crypto order books of Alpaca. No account needed.

use crate::domain::market::order_book::{BookLevel, OrderBook};
use crate::domain::market::point_in_time::Stamped;
use crate::infrastructure::core::http_client_factory::{HttpClientFactory, build_url_with_query};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use reqwest_middleware::ClientWithMiddleware;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::collections::HashMap;

const URL: &str = "https://data.alpaca.markets/v1beta3/crypto/us/latest/orderbooks";
pub const SOURCE: &str = "alpaca";
/// Levels further than this from the mid price are not kept, in basis points.
const KEPT_DEPTH_BPS: Decimal = dec!(200);

#[derive(Deserialize)]
struct Response {
    orderbooks: HashMap<String, RawBook>,
}

#[derive(Deserialize)]
struct RawBook {
    a: Vec<RawLevel>,
    b: Vec<RawLevel>,
    t: DateTime<Utc>,
}

#[derive(Deserialize)]
struct RawLevel {
    p: Decimal,
    s: Decimal,
}

pub struct AlpacaOrderBooks {
    client: ClientWithMiddleware,
}

impl Default for AlpacaOrderBooks {
    fn default() -> Self {
        Self {
            client: HttpClientFactory::create_client(),
        }
    }
}

impl AlpacaOrderBooks {
    pub async fn latest(&self, symbol: &str) -> Result<Stamped<OrderBook>> {
        let body = self
            .client
            .get(build_url_with_query(URL, &[("symbols", symbol)]))
            .send()
            .await
            .context("Failed to fetch the order book")?
            .error_for_status()?
            .text()
            .await?;
        parse(&body, symbol, Utc::now())
    }
}

fn parse(body: &str, symbol: &str, received: DateTime<Utc>) -> Result<Stamped<OrderBook>> {
    let mut response: Response =
        serde_json::from_str(body).context("Unexpected order book format")?;
    let raw = response
        .orderbooks
        .remove(symbol)
        .with_context(|| format!("No order book for {symbol}"))?;
    let levels = |side: Vec<RawLevel>| -> Vec<BookLevel> {
        side.into_iter()
            .map(|l| BookLevel {
                price: l.p,
                size: l.s,
            })
            .collect()
    };
    let mut book = OrderBook::new(levels(raw.b), levels(raw.a))
        .with_context(|| format!("Empty or crossed order book for {symbol}"))?;
    let mid = book.mid();
    let reach = mid * KEPT_DEPTH_BPS / dec!(10000);
    let best_bid = book.bids[0].price;
    let best_ask = book.asks[0].price;
    book.bids
        .retain(|l| l.price == best_bid || mid - l.price <= reach);
    book.asks
        .retain(|l| l.price == best_ask || l.price - mid <= reach);

    let event_time = raw.t.timestamp_millis();
    Ok(Stamped {
        event_time,
        // The clocks of both machines may differ a little.
        available_at: received.timestamp_millis().max(event_time),
        source: SOURCE.to_string(),
        value: book,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = r#"{"orderbooks":{"BTC/USD":{
        "a":[{"p":101,"s":0.5},{"p":100.5,"s":1.25},{"p":150,"s":9}],
        "b":[{"p":99.5,"s":2},{"p":50,"s":9}],
        "t":"2026-12-25T10:00:00.5Z"}}}"#;

    #[test]
    fn keeps_the_levels_near_the_mid_price_and_both_times() {
        let received: DateTime<Utc> = "2026-12-25T10:00:01Z".parse().unwrap();
        let book = parse(BODY, "BTC/USD", received).unwrap();
        assert_eq!(book.available_at - book.event_time, 500);
        assert_eq!(book.value.asks[0].price, dec!(100.5));
        assert_eq!(book.value.asks[0].size, dec!(1.25));
        assert_eq!((book.value.bids.len(), book.value.asks.len()), (1, 2));
        assert!(parse(BODY, "ETH/USD", received).is_err());
    }
}
