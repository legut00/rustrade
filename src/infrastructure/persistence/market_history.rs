//! Historical market data for research, in its own SQLite file.
//!
//! It is kept apart from the database of the bot: it can be rebuilt from public sources, and
//! every candle keeps its source, timeframe and the time at which it was known. Stored
//! values are never overwritten; a source that changes its history is reported as an error.

use crate::domain::market::order_book::{BookLevel, OrderBook};
use crate::domain::market::point_in_time::{Stamped, candle_available_at};
use crate::domain::market::timeframe::Timeframe;
use crate::domain::ports::MarketDataService;
use crate::domain::trading::types::{Candle, MarketEvent};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use sqlx::Row;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteRow,
};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

/// Default location, next to the other local data files.
pub const DEFAULT_PATH: &str = "data/market_history.db";

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS candles (
    source TEXT NOT NULL,
    symbol TEXT NOT NULL,
    timeframe TEXT NOT NULL,
    event_time INTEGER NOT NULL,
    available_at INTEGER NOT NULL,
    open TEXT NOT NULL,
    high TEXT NOT NULL,
    low TEXT NOT NULL,
    close TEXT NOT NULL,
    volume TEXT NOT NULL,
    PRIMARY KEY (source, symbol, timeframe, event_time),
    CHECK (available_at > event_time)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS imported_files (
    file TEXT PRIMARY KEY,
    sha256 TEXT NOT NULL,
    candles INTEGER NOT NULL,
    imported_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS book_snapshots (
    source TEXT NOT NULL,
    symbol TEXT NOT NULL,
    event_time INTEGER NOT NULL,
    available_at INTEGER NOT NULL,
    bids TEXT NOT NULL,
    asks TEXT NOT NULL,
    PRIMARY KEY (source, symbol, available_at)
) WITHOUT ROWID;
"#;

/// A file whose content was checked against its published digest.
#[derive(Debug, Clone, Copy)]
pub struct VerifiedFile<'a> {
    pub name: &'a str,
    pub sha256: &'a str,
}

#[derive(Clone)]
pub struct MarketHistory {
    pool: SqlitePool,
}

impl MarketHistory {
    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        Self::connect(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(std::time::Duration::from_secs(30)),
            4,
        )
        .await
        .with_context(|| format!("Failed to open {}", path.display()))
    }

    /// Temporary store that disappears with the value.
    pub async fn in_memory() -> Result<Self> {
        Self::connect(SqliteConnectOptions::from_str("sqlite::memory:")?, 1).await
    }

    async fn connect(options: SqliteConnectOptions, connections: u32) -> Result<Self> {
        let pool = SqlitePoolOptions::new()
            .max_connections(connections)
            .connect_with(options)
            .await?;
        sqlx::raw_sql(SCHEMA).execute(&pool).await?;
        Ok(Self { pool })
    }

    /// Add candles, and the file they come from, in one transaction. Returns how many were
    /// new. Fails, storing nothing, when a stored candle has other values.
    pub async fn import(
        &self,
        source: &str,
        timeframe: Timeframe,
        candles: &[Candle],
        file: Option<VerifiedFile<'_>>,
    ) -> Result<usize> {
        let mut tx = self.pool.begin().await?;
        let mut added = 0;
        for candle in candles {
            let inserted = sqlx::query(
                "INSERT INTO candles VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
            )
            .bind(source)
            .bind(&candle.symbol)
            .bind(timeframe.to_alpaca_string())
            .bind(candle.timestamp)
            .bind(candle_available_at(candle.timestamp, timeframe))
            .bind(candle.open.to_string())
            .bind(candle.high.to_string())
            .bind(candle.low.to_string())
            .bind(candle.close.to_string())
            .bind(candle.volume.to_string())
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if inserted == 1 {
                added += 1;
                continue;
            }
            let row = sqlx::query(
                "SELECT * FROM candles
                 WHERE source = ? AND symbol = ? AND timeframe = ? AND event_time = ?",
            )
            .bind(source)
            .bind(&candle.symbol)
            .bind(timeframe.to_alpaca_string())
            .bind(candle.timestamp)
            .fetch_one(&mut *tx)
            .await?;
            let stored = read_candle(&row)?.value;
            if &stored != candle {
                bail!("{source} changed a candle: stored {stored:?}, received {candle:?}");
            }
        }
        if let Some(file) = file {
            sqlx::query("INSERT INTO imported_files VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING")
                .bind(file.name)
                .bind(file.sha256)
                .bind(i64::try_from(candles.len())?)
                .bind(Utc::now().timestamp_millis())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(added)
    }

    pub async fn has_file(&self, name: &str) -> Result<bool> {
        Ok(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM imported_files WHERE file = ?")
                .bind(name)
                .fetch_one(&self.pool)
                .await?
                > 0,
        )
    }

    /// Candles that open between `start` and `end`, both included, oldest first.
    pub async fn candles(
        &self,
        source: &str,
        symbol: &str,
        timeframe: Timeframe,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<Stamped<Candle>>> {
        sqlx::query(
            "SELECT * FROM candles
             WHERE source = ? AND symbol = ? AND timeframe = ? AND event_time BETWEEN ? AND ?
             ORDER BY event_time",
        )
        .bind(source)
        .bind(symbol)
        .bind(timeframe.to_alpaca_string())
        .bind(start.timestamp_millis())
        .bind(end.timestamp_millis())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(read_candle)
        .collect()
    }

    pub async fn save_book(&self, symbol: &str, book: &Stamped<OrderBook>) -> Result<()> {
        sqlx::query("INSERT INTO book_snapshots VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING")
            .bind(&book.source)
            .bind(symbol)
            .bind(book.event_time)
            .bind(book.available_at)
            .bind(levels_to_json(&book.value.bids)?)
            .bind(levels_to_json(&book.value.asks)?)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn books(&self, source: &str, symbol: &str) -> Result<Vec<Stamped<OrderBook>>> {
        sqlx::query(
            "SELECT * FROM book_snapshots WHERE source = ? AND symbol = ? ORDER BY available_at",
        )
        .bind(source)
        .bind(symbol)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| {
            let book = OrderBook::new(
                levels_from_json(row.try_get("bids")?)?,
                levels_from_json(row.try_get("asks")?)?,
            );
            Ok(Stamped {
                event_time: row.try_get("event_time")?,
                available_at: row.try_get("available_at")?,
                source: row.try_get("source")?,
                value: book.context("Invalid order book in the store")?,
            })
        })
        .collect()
    }
}

fn read_candle(row: &SqliteRow) -> Result<Stamped<Candle>> {
    let number = |column: &str| -> Result<Decimal> {
        Decimal::from_str(row.try_get(column)?)
            .with_context(|| format!("Invalid {column} in the market history"))
    };
    let event_time = row.try_get("event_time")?;
    Ok(Stamped {
        event_time,
        available_at: row.try_get("available_at")?,
        source: row.try_get("source")?,
        value: Candle {
            symbol: row.try_get("symbol")?,
            open: number("open")?,
            high: number("high")?,
            low: number("low")?,
            close: number("close")?,
            volume: number("volume")?,
            timestamp: event_time,
        },
    })
}

fn levels_to_json(levels: &[BookLevel]) -> Result<String> {
    let pairs: Vec<[Decimal; 2]> = levels.iter().map(|l| [l.price, l.size]).collect();
    Ok(serde_json::to_string(&pairs)?)
}

fn levels_from_json(json: &str) -> Result<Vec<BookLevel>> {
    let pairs: Vec<[Decimal; 2]> = serde_json::from_str(json)?;
    Ok(pairs
        .into_iter()
        .map(|[price, size]| BookLevel { price, size })
        .collect())
}

/// Serves the stored candles of one source to a backtest. It has no live prices.
pub struct StoredMarketData {
    history: Arc<MarketHistory>,
    source: String,
}

impl StoredMarketData {
    pub fn new(history: Arc<MarketHistory>, source: &str) -> Self {
        Self {
            history,
            source: source.to_string(),
        }
    }
}

#[async_trait]
impl MarketDataService for StoredMarketData {
    async fn subscribe(&self, _: Vec<String>) -> Result<tokio::sync::mpsc::Receiver<MarketEvent>> {
        bail!("Stored market data has no live prices")
    }

    async fn get_top_movers(&self) -> Result<Vec<String>> {
        bail!("Stored market data has no live prices")
    }

    async fn get_tradable_assets(&self) -> Result<Vec<String>> {
        bail!("Stored market data has no list of assets")
    }

    async fn get_prices(
        &self,
        _: Vec<String>,
    ) -> Result<std::collections::HashMap<String, Decimal>> {
        bail!("Stored market data has no live prices")
    }

    async fn get_historical_bars(
        &self,
        symbol: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        timeframe: &str,
    ) -> Result<Vec<Candle>> {
        let candles = self
            .history
            .candles(&self.source, symbol, timeframe.parse()?, start, end)
            .await?;
        Ok(candles.into_iter().map(|c| c.value).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn candle(timestamp: i64, close: Decimal) -> Candle {
        Candle {
            symbol: "BTC/USD".to_string(),
            open: dec!(100),
            high: dec!(200),
            low: dec!(50),
            close,
            volume: dec!(1.23456789),
            timestamp,
        }
    }

    fn at(ms: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(ms).unwrap()
    }

    #[tokio::test]
    async fn candles_keep_source_timeframe_and_availability() {
        let history = MarketHistory::in_memory().await.unwrap();
        let tf = Timeframe::OneHour;
        let candles = [candle(0, dec!(101)), candle(3_600_000, dec!(102))];
        let file = VerifiedFile {
            name: "a.zip",
            sha256: "00",
        };
        assert!(!history.has_file("a.zip").await.unwrap());
        let import = history.import("binance", tf, &candles, Some(file)).await;
        assert_eq!(import.unwrap(), 2);
        assert!(history.has_file("a.zip").await.unwrap());
        assert_eq!(
            history.import("binance", tf, &candles, None).await.unwrap(),
            0
        );
        history
            .import("alpaca", tf, &[candle(0, dec!(99))], None)
            .await
            .unwrap();

        let read = history
            .candles("binance", "BTC/USD", tf, at(0), at(3_600_000))
            .await
            .unwrap();
        assert_eq!(read.len(), 2);
        assert_eq!(read[1].value, candles[1]);
        assert_eq!(read[1].available_at, 7_200_000);
        assert_eq!(read[1].source, "binance");
        let other = history
            .candles("binance", "BTC/USD", Timeframe::OneDay, at(0), at(1))
            .await;
        assert!(other.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_source_that_rewrites_history_is_an_error_and_changes_nothing() {
        let history = MarketHistory::in_memory().await.unwrap();
        let tf = Timeframe::OneHour;
        history
            .import("binance", tf, &[candle(0, dec!(101))], None)
            .await
            .unwrap();
        let revised = [candle(3_600_000, dec!(102)), candle(0, dec!(150))];
        assert!(history.import("binance", tf, &revised, None).await.is_err());
        let read = history
            .candles("binance", "BTC/USD", tf, at(0), at(3_600_000))
            .await
            .unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].value.close, dec!(101));
    }

    #[tokio::test]
    async fn order_books_survive_a_round_trip() {
        let history = MarketHistory::in_memory().await.unwrap();
        let level = |price| BookLevel {
            price,
            size: dec!(0.5),
        };
        let book = Stamped {
            event_time: 1,
            available_at: 2,
            source: "alpaca".to_string(),
            value: OrderBook::new(vec![level(dec!(99))], vec![level(dec!(101.25))]).unwrap(),
        };
        history.save_book("BTC/USD", &book).await.unwrap();
        assert_eq!(
            history.books("alpaca", "BTC/USD").await.unwrap(),
            vec![book]
        );
    }
}
