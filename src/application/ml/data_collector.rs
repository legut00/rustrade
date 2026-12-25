use crate::domain::ml::feature_registry::{self, FEATURE_NAMES};
use crate::domain::trading::types::FeatureSet;
use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::path::PathBuf;
use tracing::{debug, error, warn};

const MINUTE_MS: i64 = 60_000;
/// Horizons of the labels: 1, 5 and 15 minutes. The last one must be the longest.
const HORIZONS_MS: [i64; 3] = [MINUTE_MS, 5 * MINUTE_MS, 15 * MINUTE_MS];
/// A price this much later than the horizon no longer measures that horizon.
const LABEL_TOLERANCE_MS: i64 = MINUTE_MS / 2;

/// Writes the features of each candle with the return that followed it.
///
/// A label is only written when there is a price at its horizon: with 15-minute candles the
/// 1 and 5 minute labels stay empty, and a candle followed by a gap is dropped.
pub struct DataCollector {
    /// Candles waiting for their labels, by symbol.
    pending: HashMap<String, VecDeque<PendingDataPoint>>,
    output_path: PathBuf,
}

struct PendingDataPoint {
    timestamp: i64,
    symbol: String,
    price: f64,
    // Store raw features vector directly from registry to ensure consistency
    features: Vec<f64>,
    /// Returns after each of `HORIZONS_MS`.
    returns: [Option<f64>; 3],
}

impl DataCollector {
    pub fn new(output_path: PathBuf) -> Self {
        Self {
            pending: HashMap::new(),
            output_path,
        }
    }

    /// Add a candle. `timestamp` in milliseconds.
    pub fn process_update(
        &mut self,
        symbol: &str,
        price: f64,
        timestamp: i64,
        feature_set: &FeatureSet,
    ) {
        if !price.is_finite() || price <= 0.0 {
            warn!("Training data: ignoring price {price} of {symbol}");
            return;
        }
        let queue = self.pending.entry(symbol.to_string()).or_default();
        for point in queue.iter_mut() {
            let elapsed = timestamp - point.timestamp;
            for (label, horizon) in point.returns.iter_mut().zip(HORIZONS_MS) {
                if (horizon..=horizon + LABEL_TOLERANCE_MS).contains(&elapsed) {
                    label.get_or_insert((price - point.price) / point.price);
                }
            }
        }

        // Points past the longest horizon will not get more labels.
        let done = queue.partition_point(|p| timestamp - p.timestamp >= HORIZONS_MS[2]);
        let finished: Vec<_> = queue.drain(..done).collect();

        queue.push_back(PendingDataPoint {
            timestamp,
            symbol: symbol.to_string(),
            price,
            // Use Registry to extract features in guaranteed order
            features: feature_registry::features_to_f64_vector(feature_set),
            returns: [None; 3],
        });

        for point in finished {
            if point.returns[2].is_some() {
                self.write_to_csv(&point);
            } else {
                debug!(
                    "Training data: dropping {} at {}, no price 15 minutes later",
                    point.symbol, point.timestamp
                );
            }
        }
    }

    fn write_to_csv(&self, data: &PendingDataPoint) {
        let file_exists = self.output_path.exists();

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.output_path);

        match file {
            Ok(f) => {
                let mut wtr = csv::WriterBuilder::new()
                    .has_headers(false) // We maintain headers manually to ensure ordering
                    .from_writer(f);

                // Write Header if new file
                if !file_exists {
                    let mut headers = vec!["timestamp".to_string(), "symbol".to_string()];
                    headers.extend(FEATURE_NAMES.iter().map(|s| s.to_string()));
                    headers.push("return_1m".to_string());
                    headers.push("return_5m".to_string());
                    headers.push("return_15m".to_string());

                    if let Err(e) = wtr.write_record(&headers) {
                        error!("Failed to write CSV headers: {}", e);
                    }
                }

                // Write Data Row
                // We need to manually construct the record strings because we have mixed types
                // efficient enough for logging
                let mut record = Vec::with_capacity(FEATURE_NAMES.len() + 5);
                record.push(data.timestamp.to_string());
                record.push(data.symbol.clone());

                // Add features
                for val in &data.features {
                    record.push(val.to_string());
                }

                // Add Labels
                // Empty when there was no price at that horizon
                record.extend(
                    data.returns
                        .iter()
                        .map(|label| label.map_or(String::new(), |r| r.to_string())),
                );

                if let Err(e) = wtr.write_record(record) {
                    error!("Failed to serialize training data: {}", e);
                }

                if let Err(e) = wtr.flush() {
                    error!("Failed to flush CSV writer: {}", e);
                }
            }
            Err(e) => {
                error!("Failed to open training data file: {}", e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed (symbol, minute, price) and return the labels written as (symbol, 1m, 5m, 15m).
    fn labels(updates: &[(&str, i64, f64)]) -> Vec<(String, String, String, String)> {
        let path = std::env::temp_dir().join(format!("labels-{}.csv", uuid::Uuid::new_v4()));
        let mut collector = DataCollector::new(path.clone());
        for (symbol, minute, price) in updates {
            collector.process_update(symbol, *price, minute * MINUTE_MS, &FeatureSet::default());
        }
        let Ok(mut reader) = csv::Reader::from_path(&path) else {
            return vec![];
        };
        let rows = reader
            .records()
            .map(|row| {
                let row = row.unwrap();
                let last = |i: usize| row[row.len() - i].to_string();
                (row[1].to_string(), last(3), last(2), last(1))
            })
            .collect();
        std::fs::remove_file(path).unwrap();
        rows
    }

    #[test]
    fn each_label_uses_the_price_at_its_own_horizon() {
        let updates: Vec<_> = (0..=15).map(|m| ("BTC/USD", m, 100.0 + m as f64)).collect();
        assert_eq!(
            labels(&updates),
            vec![(
                "BTC/USD".to_string(),
                "0.01".to_string(),
                "0.05".to_string(),
                "0.15".to_string()
            )]
        );
    }

    #[test]
    fn symbols_do_not_share_prices() {
        let updates: Vec<_> = (0..=15)
            .flat_map(|m| [("BTC/USD", m, 100.0), ("ETH/USD", m, 10.0)])
            .collect();
        for (_, one, five, fifteen) in labels(&updates) {
            assert_eq!(
                (one.as_str(), five.as_str(), fifteen.as_str()),
                ("0", "0", "0")
            );
        }
    }

    #[test]
    fn a_missing_price_gives_an_empty_label_or_no_row() {
        // 15-minute candles only measure the longest horizon.
        let rows = labels(&[("BTC/USD", 0, 100.0), ("BTC/USD", 15, 110.0)]);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].1.as_str(), rows[0].2.as_str()), ("", ""));
        assert_eq!(rows[0].3, "0.1");
        // The next price arrives an hour later.
        assert!(labels(&[("BTC/USD", 0, 100.0), ("BTC/USD", 60, 110.0)]).is_empty());
    }
}
