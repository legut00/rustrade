//! Public monthly kline archives of Binance (https://data.binance.vision). No account needed.

use crate::domain::market::timeframe::Timeframe;
use crate::domain::trading::types::{Candle, denormalize_crypto_symbol};
use crate::infrastructure::core::http_client_factory::HttpClientFactory;
use anyhow::{Context, Result, bail, ensure};
use chrono::NaiveDate;
use reqwest_middleware::ClientWithMiddleware;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read};
use std::str::FromStr;

const BASE_URL: &str = "https://data.binance.vision/data/spot/monthly/klines";
/// Timestamps at or above this value are microseconds: as milliseconds they would be past
/// the year 5000. The archives switched to microseconds in 2025.
const FIRST_MICROSECOND_VALUE: i64 = 100_000_000_000_000;
/// Limit for the size of an extracted file. A month of 1-minute candles takes about 10 MB.
const MAX_CSV_BYTES: u64 = 100_000_000;

/// A verified archive.
#[derive(Debug, Clone)]
pub struct ArchiveMonth {
    pub file: String,
    pub sha256: String,
    pub candles: Vec<Candle>,
    /// Candles left out because they do not open on the grid of their timeframe.
    pub misaligned: usize,
}

pub struct BinanceArchive {
    client: ClientWithMiddleware,
    base_url: String,
}

impl Default for BinanceArchive {
    fn default() -> Self {
        Self::new(BASE_URL)
    }
}

impl BinanceArchive {
    pub fn new(base_url: &str) -> Self {
        Self {
            client: HttpClientFactory::create_client(),
            base_url: base_url.to_string(),
        }
    }

    /// Name of the archive with the candles of the month that contains `month`.
    pub fn file_name(symbol: &str, timeframe: Timeframe, month: NaiveDate) -> String {
        format!(
            "{}-{}-{}.zip",
            archive_symbol(symbol),
            timeframe.to_binance_string(),
            month.format("%Y-%m")
        )
    }

    /// Download a month, check it against its published SHA-256 and parse it.
    pub async fn fetch_month(
        &self,
        symbol: &str,
        timeframe: Timeframe,
        month: NaiveDate,
    ) -> Result<ArchiveMonth> {
        let file = Self::file_name(symbol, timeframe, month);
        let url = format!(
            "{}/{}/{}/{}",
            self.base_url,
            archive_symbol(symbol),
            timeframe.to_binance_string(),
            file
        );
        let checksum_url = format!("{url}.CHECKSUM");
        let (zip, checksum) = tokio::try_join!(self.get(&url), self.get(&checksum_url))?;
        let sha256 = verify_checksum(&zip, &String::from_utf8_lossy(&checksum), &file)?;
        let (candles, misaligned) = parse_klines(&unzip_single(&zip)?, symbol, timeframe)
            .with_context(|| format!("Invalid content in {file}"))?;
        Ok(ArchiveMonth {
            file,
            sha256,
            candles,
            misaligned,
        })
    }

    async fn get(&self, url: &str) -> Result<Vec<u8>> {
        let response = self
            .client
            .get(url)
            .send()
            .await
            .with_context(|| format!("Failed to download {url}"))?
            .error_for_status()?;
        Ok(response.bytes().await?.to_vec())
    }
}

/// Binance quotes bitcoin in USDT: BTC/USD is read from BTCUSDT.
fn archive_symbol(symbol: &str) -> String {
    let symbol = denormalize_crypto_symbol(symbol);
    if symbol.ends_with("USD") {
        symbol + "T"
    } else {
        symbol
    }
}

/// Returns the digest when it matches the line `<sha256>  <file>` published with the file.
fn verify_checksum(content: &[u8], published: &str, file: &str) -> Result<String> {
    let mut fields = published.split_whitespace();
    let expected = fields.next().context("Empty checksum file")?;
    ensure!(
        fields.next() == Some(file),
        "The checksum does not refer to {file}"
    );
    let actual = hex::encode(Sha256::digest(content));
    ensure!(
        actual.eq_ignore_ascii_case(expected),
        "Checksum mismatch in {file}: expected {expected}, got {actual}"
    );
    Ok(actual)
}

fn unzip_single(content: &[u8]) -> Result<String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(content)).context("Not a zip file")?;
    ensure!(
        archive.len() == 1,
        "Expected one file in the archive, found {}",
        archive.len()
    );
    let mut csv = String::new();
    let read = archive
        .by_index(0)?
        .take(MAX_CSV_BYTES)
        .read_to_string(&mut csv)?;
    ensure!(
        read as u64 != MAX_CSV_BYTES,
        "The extracted file is too big"
    );
    Ok(csv)
}

fn to_millis(timestamp: i64) -> i64 {
    if timestamp >= FIRST_MICROSECOND_VALUE {
        timestamp.div_euclid(1000)
    } else {
        timestamp
    }
}

/// Columns: open time, open, high, low, close, volume, close time, and others not used.
///
/// Returns the candles and how many were left out for opening off the grid. That happened
/// for a day in February 2018, when Binance came back from an outage with 15-minute candles
/// opening at 09:58:14. Moving them would falsify when they were known, so they count as
/// missing. Any other inconsistency is an error.
fn parse_klines(csv: &str, symbol: &str, timeframe: Timeframe) -> Result<(Vec<Candle>, usize)> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .from_reader(csv.as_bytes());
    let step = timeframe.to_seconds() * 1000;
    let mut candles: Vec<Candle> = Vec::new();
    let mut misaligned = 0;
    for (line, record) in reader.records().enumerate() {
        let record = record?;
        // Some archives have a header line.
        if line == 0 && record.get(0).is_some_and(|f| f.parse::<i64>().is_err()) {
            continue;
        }
        let field = |i: usize| {
            record
                .get(i)
                .with_context(|| format!("line {}: missing column {i}", line + 1))
        };
        let number = |i: usize| -> Result<Decimal> {
            Decimal::from_str(field(i)?)
                .map(|d| d.normalize())
                .with_context(|| format!("line {}: bad number in column {i}", line + 1))
        };
        let candle = Candle {
            symbol: symbol.to_string(),
            timestamp: to_millis(field(0)?.parse()?),
            open: number(1)?,
            high: number(2)?,
            low: number(3)?,
            close: number(4)?,
            volume: number(5)?,
        };
        if candle.low <= Decimal::ZERO
            || candle.volume < Decimal::ZERO
            || candle.low > candle.open.min(candle.close)
            || candle.high < candle.open.max(candle.close)
        {
            bail!("line {}: inconsistent candle {candle:?}", line + 1);
        }
        if candles
            .last()
            .is_some_and(|last| last.timestamp >= candle.timestamp)
        {
            bail!("line {}: candles are not in order", line + 1);
        }
        if candle.timestamp % step == 0 {
            candles.push(candle);
        } else {
            misaligned += 1;
        }
    }
    ensure!(!candles.is_empty(), "the file has no candles");
    Ok((candles, misaligned))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::io::Write;

    const ROW: &str = "100.50000000,102,99,101,5,";

    #[test]
    fn microseconds_and_milliseconds_give_the_same_time() {
        // 2025-01-01 00:00 UTC
        let millis = format!("1735689600000,{ROW}1735690499999\n");
        let micros = format!("open_time,o,h,l,c,v,t\n1735689600000000,{ROW}1735690499999999\n");
        let parse = |csv: &str| parse_klines(csv, "BTC/USD", Timeframe::FifteenMin).unwrap();
        assert_eq!(parse(&millis), parse(&micros));
        assert_eq!(parse(&millis).0[0].timestamp, 1_735_689_600_000);
        assert_eq!(parse(&millis).0[0].open, dec!(100.5));
    }

    #[test]
    fn candles_off_the_grid_are_left_out_and_counted() {
        let csv = "1518169500000,100,102,99,101,5,0\n1518170294789,100,102,99,101,5,0\n";
        let (candles, misaligned) = parse_klines(csv, "BTC/USD", Timeframe::FifteenMin).unwrap();
        assert_eq!((candles.len(), misaligned), (1, 1));
    }

    #[test]
    fn broken_candles_are_errors_and_not_silently_dropped() {
        for csv in [
            "1735689600000,100,102,101,101,5,0\n", // low above the open
            "1735689600000,100,abc,99,101,5,0\n",
            "1735689600000,100,102,99,101,5,0\n1735689600000,100,102,99,101,5,0\n",
            "",
        ] {
            assert!(
                parse_klines(csv, "BTC/USD", Timeframe::FifteenMin).is_err(),
                "accepted {csv:?}"
            );
        }
    }

    #[test]
    fn a_file_that_does_not_match_its_checksum_is_rejected() {
        let good = format!("{}  a.zip", hex::encode(Sha256::digest(b"content")));
        assert!(verify_checksum(b"content", &good, "a.zip").is_ok());
        assert!(verify_checksum(b"c0ntent", &good, "a.zip").is_err());
        assert!(verify_checksum(b"content", &good, "b.zip").is_err());
        assert!(verify_checksum(b"content", "", "a.zip").is_err());
    }

    #[test]
    fn reads_the_only_file_of_the_archive() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file("a.csv", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"1,2,3").unwrap();
        let zip = writer.finish().unwrap().into_inner();
        assert_eq!(unzip_single(&zip).unwrap(), "1,2,3");
        assert!(unzip_single(b"not a zip").is_err());
    }

    #[test]
    fn names_follow_the_archive_convention() {
        let month = NaiveDate::from_ymd_opt(2025, 3, 17).unwrap();
        assert_eq!(
            BinanceArchive::file_name("BTC/USD", Timeframe::FourHour, month),
            "BTCUSDT-4h-2025-03.zip"
        );
        assert_eq!(archive_symbol("ETH/USDT"), "ETHUSDT");
    }
}
