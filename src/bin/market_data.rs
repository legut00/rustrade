//! Historical data for research: import, quality checks and order book recording.
//! Everything here is read-only for the exchanges; no order is ever sent.

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, Months, NaiveDate, NaiveTime, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use futures::{StreamExt, TryStreamExt};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use rustrade::application::market_data::quality::{CloseDifference, Coverage};
use rustrade::config::AssetClass;
use rustrade::domain::market::source_divergence::MAX_SOURCE_DIVERGENCE;
use rustrade::domain::market::timeframe::Timeframe;
use rustrade::domain::ports::MarketDataService;
use rustrade::domain::trading::types::Candle;
use rustrade::infrastructure::alpaca::AlpacaMarketDataService;
use rustrade::infrastructure::alpaca::order_book::{self, AlpacaOrderBooks};
use rustrade::infrastructure::binance::archive::BinanceArchive;
use rustrade::infrastructure::persistence::market_history::{
    DEFAULT_PATH, MarketHistory, VerifiedFile,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

const BINANCE: &str = "binance";
const ALPACA: &str = "alpaca";
/// Simultaneous downloads.
const DOWNLOADS: usize = 8;
/// Acceptance limits for a data set, in percent.
const MAX_MISSING_PCT: f64 = 0.5;
const MAX_DAILY_P95_PCT: f64 = 0.30;
/// Order sizes, in dollars, for the cost report.
const ORDER_SIZES: [Decimal; 4] = [dec!(1000), dec!(10000), dec!(25000), dec!(100000)];

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Cli {
    /// SQLite file with the history
    #[arg(long, global = true, default_value = DEFAULT_PATH)]
    history: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum Source {
    Binance,
    Alpaca,
}

#[derive(Subcommand)]
enum Command {
    /// Download candles and store them with their source and availability time
    Import {
        #[arg(long, value_enum)]
        source: Source,
        #[arg(long, default_value = "BTC/USD")]
        symbol: String,
        /// Comma-separated
        #[arg(long, value_delimiter = ',', default_value = "15Min,1Hour,4Hour,1Day")]
        timeframes: Vec<Timeframe>,
        /// First month (YYYY-MM)
        #[arg(long)]
        from: String,
        /// Last month, included (YYYY-MM)
        #[arg(long)]
        to: String,
    },
    /// Report missing candles and differences between sources. Fails above the limits.
    Check {
        #[arg(long, default_value = "BTC/USD")]
        symbol: String,
    },
    /// Store order book snapshots from Alpaca
    RecordBook {
        #[arg(long, default_value = "BTC/USD")]
        symbol: String,
        /// Seconds between snapshots
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
        every: u64,
        /// Snapshots to take. Default: until stopped
        #[arg(long)]
        count: Option<u64>,
    },
    /// Spread and cost of market orders in the stored order books
    BookReport {
        #[arg(long, default_value = "BTC/USD")]
        symbol: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    let cli = Cli::parse();
    let history = MarketHistory::open(&cli.history).await?;
    match cli.command {
        Command::Import {
            source,
            symbol,
            timeframes,
            from,
            to,
        } => {
            let months = months_between(&from, &to)?;
            match source {
                Source::Binance => import_binance(&history, &symbol, &timeframes, &months).await,
                Source::Alpaca => import_alpaca(&history, &symbol, &timeframes, &months).await,
            }
        }
        Command::Check { symbol } => check(&history, &symbol).await,
        Command::RecordBook {
            symbol,
            every,
            count,
        } => record_book(&history, &symbol, Duration::from_secs(every), count).await,
        Command::BookReport { symbol } => book_report(&history, &symbol).await,
    }
}

fn months_between(from: &str, to: &str) -> Result<Vec<NaiveDate>> {
    let parse = |month: &str| {
        NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d")
            .with_context(|| format!("Invalid month {month}, expected YYYY-MM"))
    };
    let (from, to) = (parse(from)?, parse(to)?);
    ensure!(from <= to, "The first month is after the last one");
    Ok((0..)
        .map_while(|i| from.checked_add_months(Months::new(i)))
        .take_while(|month| *month <= to)
        .collect())
}

async fn import_binance(
    history: &MarketHistory,
    symbol: &str,
    timeframes: &[Timeframe],
    months: &[NaiveDate],
) -> Result<()> {
    let archive = BinanceArchive::default();
    for timeframe in timeframes.iter().copied() {
        let mut pending = Vec::new();
        for month in months {
            let file = BinanceArchive::file_name(symbol, timeframe, *month);
            if !history.has_file(&file).await? {
                pending.push(*month);
            }
        }
        let (files, mut added, mut misaligned) = (pending.len(), 0, 0);
        let mut downloads = futures::stream::iter(pending)
            .map(|month| archive.fetch_month(symbol, timeframe, month))
            .buffered(DOWNLOADS);
        while let Some(month) = downloads.try_next().await? {
            let file = VerifiedFile {
                name: &month.file,
                sha256: &month.sha256,
            };
            misaligned += month.misaligned;
            added += history
                .import(BINANCE, timeframe, &month.candles, Some(file))
                .await?;
        }
        println!(
            "binance {symbol} {timeframe}: {files} files verified, {added} new candles, {misaligned} off the grid left out"
        );
    }
    Ok(())
}

async fn import_alpaca(
    history: &MarketHistory,
    symbol: &str,
    timeframes: &[Timeframe],
    months: &[NaiveDate],
) -> Result<()> {
    dotenvy::dotenv().ok();
    let alpaca = AlpacaMarketDataService::for_research(AssetClass::Crypto)?;
    let (Some(first), Some(last)) = (months.first(), months.last()) else {
        return Ok(());
    };
    let start = first.and_time(NaiveTime::MIN).and_utc();
    let end = (*last + Months::new(1)).and_time(NaiveTime::MIN).and_utc()
        - chrono::Duration::milliseconds(1);
    ensure!(end < Utc::now(), "The last month is not finished");
    for timeframe in timeframes.iter().copied() {
        let candles: Vec<Candle> = alpaca
            .get_historical_bars(symbol, start, end, timeframe.to_alpaca_string())
            .await?
            .into_iter()
            .map(without_float_noise)
            .collect();
        ensure!(!candles.is_empty(), "Alpaca returned no candles");
        let added = history.import(ALPACA, timeframe, &candles, None).await?;
        println!("alpaca {symbol} {timeframe}: {added} new candles");
    }
    Ok(())
}

/// The API sends floating point numbers; their binary representation adds digits.
fn without_float_noise(candle: Candle) -> Candle {
    let clean = |value: Decimal| value.round_dp(9).normalize();
    Candle {
        open: clean(candle.open),
        high: clean(candle.high),
        low: clean(candle.low),
        close: clean(candle.close),
        volume: clean(candle.volume),
        ..candle
    }
}

async fn stored(
    history: &MarketHistory,
    source: &str,
    symbol: &str,
    timeframe: Timeframe,
) -> Result<Vec<Candle>> {
    Ok(history
        .candles(
            source,
            symbol,
            timeframe,
            DateTime::UNIX_EPOCH,
            DateTime::<Utc>::MAX_UTC,
        )
        .await?
        .into_iter()
        .map(|c| c.value)
        .collect())
}

fn by_year(candles: &[Candle]) -> BTreeMap<i32, Vec<Candle>> {
    let mut years: BTreeMap<i32, Vec<Candle>> = BTreeMap::new();
    for candle in candles {
        let year = DateTime::from_timestamp_millis(candle.timestamp).map_or(0, |t| t.year());
        years.entry(year).or_default().push(candle.clone());
    }
    years
}

fn time(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms).map_or_else(
        || ms.to_string(),
        |t| t.format("%Y-%m-%d %H:%M").to_string(),
    )
}

async fn check(history: &MarketHistory, symbol: &str) -> Result<()> {
    let mut failures = Vec::new();
    println!("Missing candles (limit {MAX_MISSING_PCT}%)");
    for source in [BINANCE, ALPACA] {
        for timeframe in Timeframe::all() {
            let candles = stored(history, source, symbol, timeframe).await?;
            let (Some(first), Some(last)) = (candles.first(), candles.last()) else {
                continue;
            };
            let coverage = Coverage::measure(&candles, timeframe)?;
            println!(
                "  {source:8} {timeframe:6} {} to {}: {} of {} present, {} missing in {} gaps ({:.3}%)",
                time(first.timestamp),
                time(last.timestamp),
                coverage.present,
                coverage.expected,
                coverage.missing(),
                coverage.gaps.len(),
                coverage.missing_pct()
            );
            if let Some(gap) = coverage.gaps.iter().max_by_key(|g| g.missing) {
                println!(
                    "           longest gap: {} candles from {}",
                    gap.missing,
                    time(gap.from)
                );
            }
            if coverage.missing_pct() >= MAX_MISSING_PCT {
                failures.push(format!("{source} {timeframe}: too many missing candles"));
            }
        }
    }

    println!(
        "Difference between closes, Binance against Alpaca (daily p95 limit {MAX_DAILY_P95_PCT}%)"
    );
    for timeframe in Timeframe::all() {
        let binance = stored(history, BINANCE, symbol, timeframe).await?;
        let alpaca = stored(history, ALPACA, symbol, timeframe).await?;
        for (year, reference) in by_year(&alpaca) {
            let Some(d) = CloseDifference::measure(&binance, &reference, MAX_SOURCE_DIVERGENCE)
            else {
                continue;
            };
            println!(
                "  {timeframe:6} {year}: {} compared, median {:.3}%, p95 {:.3}%, max {:.3}%, above {}%: {:.3}% of candles",
                d.compared,
                d.median_pct,
                d.p95_pct,
                d.max_pct,
                (MAX_SOURCE_DIVERGENCE * dec!(100)).normalize(),
                d.above_limit_pct
            );
            if timeframe == Timeframe::OneDay && d.p95_pct >= MAX_DAILY_P95_PCT {
                failures.push(format!("daily closes of {year} differ too much"));
            }
        }
    }
    ensure!(failures.is_empty(), "Rejected: {}", failures.join("; "));
    println!("Accepted");
    Ok(())
}

async fn record_book(
    history: &MarketHistory,
    symbol: &str,
    every: Duration,
    count: Option<u64>,
) -> Result<()> {
    let books = AlpacaOrderBooks::default();
    let mut ticks = tokio::time::interval(every);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (mut taken, mut failed) = (0u64, 0u64);
    while count.is_none_or(|count| taken < count) {
        ticks.tick().await;
        taken += 1;
        // A failed request leaves a hole in the record; it must not end the recording.
        let saved = match books.latest(symbol).await {
            Ok(book) => history.save_book(symbol, &book).await,
            Err(e) => Err(e),
        };
        if let Err(e) = saved {
            failed += 1;
            tracing::warn!("Order book not recorded: {e:#}");
        }
    }
    println!("{} order books recorded, {failed} failed", taken - failed);
    ensure!(failed < taken, "No order book was recorded");
    Ok(())
}

async fn book_report(history: &MarketHistory, symbol: &str) -> Result<()> {
    let books = history.books(order_book::SOURCE, symbol).await?;
    let (Some(first), Some(last)) = (books.first(), books.last()) else {
        println!("No order books recorded for {symbol}");
        return Ok(());
    };
    println!(
        "{} order books of {symbol}, {} to {}. Basis points over the mid price:",
        books.len(),
        time(first.available_at),
        time(last.available_at)
    );
    let print = |name: String, mut values: Vec<Decimal>| {
        values.sort();
        let at = |p: usize| {
            values
                .get((values.len() * p).div_ceil(100).max(1) - 1)
                .map_or("-".to_string(), |v| v.round_dp(2).to_string())
        };
        println!(
            "  {name:14} median {:>7}  p95 {:>7}  max {:>7}  ({} of {})",
            at(50),
            at(95),
            at(100),
            values.len(),
            books.len()
        );
    };
    print(
        "spread".to_string(),
        books.iter().map(|b| b.value.spread_bps()).collect(),
    );
    for size in ORDER_SIZES {
        let costs = |cost: fn(&rustrade::domain::market::order_book::OrderBook, Decimal) -> _| {
            books.iter().filter_map(|b| cost(&b.value, size)).collect()
        };
        print(
            format!("buy {size}"),
            costs(rustrade::domain::market::order_book::OrderBook::buy_cost_bps),
        );
        print(
            format!("sell {size}"),
            costs(rustrade::domain::market::order_book::OrderBook::sell_cost_bps),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months_include_both_ends() {
        let months = months_between("2017-11", "2018-02").unwrap();
        assert_eq!(months.len(), 4);
        assert_eq!(months[3], NaiveDate::from_ymd_opt(2018, 2, 1).unwrap());
        assert!(months_between("2018-02", "2017-11").is_err());
        assert!(months_between("2018", "2019").is_err());
    }
}
