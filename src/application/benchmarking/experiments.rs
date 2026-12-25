//! Experiment registry: every backtest leaves a trace, so results can be reproduced and the
//! number of variants tried is known when judging the best one.

use crate::application::agents::analyst_config::AnalystConfig;
use crate::application::optimization::simulator::{BacktestResult, SourceAudit};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// What was run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentSpec {
    pub symbol: String,
    pub strategy: String,
    pub timeframe: String,
    /// Origin of the candles that produce the signals.
    pub signal_source: String,
    /// Origin of the prices at which orders fill and positions are valued.
    pub execution_source: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

/// One line of `experiments.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExperimentRecord {
    pub id: String,
    /// Same value for runs with the same specification, parameters and costs. The number of
    /// distinct values is the number of variants tried.
    pub variant: String,
    pub recorded_at: DateTime<Utc>,
    pub code_version: String,
    /// Commit of the source tree when the run was recorded, with `-dirty` when it had
    /// uncommitted changes. `None` when git is not available.
    pub git_commit: Option<String>,
    pub spec: ExperimentSpec,
    pub costs: String,
    pub parameters: serde_json::Value,
    pub initial_equity: Decimal,
    pub final_equity: Decimal,
    pub return_pct: Decimal,
    pub buy_and_hold_pct: Decimal,
    pub max_drawdown_pct: Decimal,
    pub sharpe_ratio: f64,
    pub closed_trades: usize,
    pub fills: usize,
    pub total_fees: Decimal,
    /// Agreement between both sources, when they differ.
    pub source_audit: Option<SourceAudit>,
}

/// Appends records to `experiments.jsonl` and stores the fills, trades and daily equity of
/// each run in `experiments/<id>.json`.
pub struct ExperimentRegistry {
    dir: PathBuf,
}

impl ExperimentRegistry {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn record(
        &self,
        spec: ExperimentSpec,
        config: &AnalystConfig,
        result: &BacktestResult,
    ) -> Result<ExperimentRecord> {
        let costs = config.fee_model.description();
        let parameters =
            serde_json::to_value(config).context("Failed to serialize the parameters")?;
        let record = ExperimentRecord {
            id: uuid::Uuid::new_v4().to_string(),
            variant: variant_hash(&spec, &costs, &parameters)?,
            recorded_at: Utc::now(),
            code_version: env!("CARGO_PKG_VERSION").to_string(),
            git_commit: source_commit(Path::new(env!("CARGO_MANIFEST_DIR"))),
            spec,
            costs,
            parameters,
            initial_equity: result.initial_equity,
            final_equity: result.final_equity,
            return_pct: result.total_return_pct,
            buy_and_hold_pct: result.buy_and_hold_return_pct,
            max_drawdown_pct: result.max_drawdown_pct,
            sharpe_ratio: result.metrics().sharpe_ratio,
            closed_trades: result.closed_trades.len(),
            fills: result.trades.len(),
            total_fees: result.total_fees,
            source_audit: result.source_audit.clone(),
        };

        let details_dir = self.dir.join("experiments");
        fs::create_dir_all(&details_dir)
            .with_context(|| format!("Failed to create {}", details_dir.display()))?;
        let fills: Vec<_> = result
            .trades
            .iter()
            .map(|fill| {
                serde_json::json!({
                    "timestamp": fill.timestamp,
                    "symbol": fill.symbol,
                    "side": format!("{:?}", fill.side),
                    "quantity": fill.quantity,
                    "price": fill.price,
                })
            })
            .collect();
        let details = serde_json::json!({
            "id": record.id,
            "fills": fills,
            "closed_trades": result.closed_trades,
            "daily_equity": result.daily_equity,
        });
        fs::write(
            details_dir.join(format!("{}.json", record.id)),
            serde_json::to_vec(&details)?,
        )
        .context("Failed to write the experiment details")?;

        // One write call per line, so parallel runs do not interleave.
        let mut line = serde_json::to_string(&record)?;
        line.push('\n');
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("experiments.jsonl"))
            .and_then(|mut file| file.write_all(line.as_bytes()))
            .context("Failed to append to experiments.jsonl")?;
        Ok(record)
    }
}

fn variant_hash(
    spec: &ExperimentSpec,
    costs: &str,
    parameters: &serde_json::Value,
) -> Result<String> {
    let input = serde_json::to_vec(&(spec, costs, parameters))?;
    let digest = Sha256::digest(input);
    Ok(digest.iter().take(8).map(|b| format!("{b:02x}")).collect())
}

fn source_commit(source: &Path) -> Option<String> {
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(source)
            .args(args)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let commit = git(&["rev-parse", "--short", "HEAD"])?;
    let changes = git(&["status", "--porcelain", "--untracked-files=no"])?;
    Some(if changes.is_empty() {
        commit
    } else {
        format!("{commit}-dirty")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::trading::fee_model::TieredFeeModel;
    use rust_decimal_macros::dec;
    use std::sync::Arc;

    fn spec() -> ExperimentSpec {
        ExperimentSpec {
            symbol: "BTC/USD".to_string(),
            strategy: "SMC Risk-8".to_string(),
            timeframe: "15Min".to_string(),
            signal_source: "binance".to_string(),
            execution_source: "alpaca".to_string(),
            start: DateTime::from_timestamp_millis(0).unwrap(),
            end: DateTime::from_timestamp_millis(86_400_000).unwrap(),
        }
    }

    fn config(fee: Decimal) -> AnalystConfig {
        AnalystConfig {
            fee_model: Arc::new(TieredFeeModel::new(fee, fee, dec!(0.001))),
            ..Default::default()
        }
    }

    fn result() -> BacktestResult {
        BacktestResult {
            trades: vec![],
            closed_trades: vec![],
            total_fees: dec!(12.5),
            initial_equity: dec!(1000),
            final_equity: dec!(990),
            total_return_pct: dec!(-1),
            buy_and_hold_return_pct: dec!(-2),
            max_drawdown_pct: dec!(3),
            daily_equity: vec![(0, dec!(1000)), (86_400_000, dec!(990))],
            periods_per_year: 365.0,
            source_audit: None,
            alpha: 0.0,
            beta: 0.0,
            benchmark_correlation: 0.0,
        }
    }

    #[test]
    fn every_run_is_appended_with_version_costs_parameters_and_result() {
        let dir = std::env::temp_dir().join(format!("rustrade-exp-{}", uuid::Uuid::new_v4()));
        let registry = ExperimentRegistry::new(&dir);
        for fee in [dec!(0.0025), dec!(0.0025), dec!(0.0035)] {
            registry.record(spec(), &config(fee), &result()).unwrap();
        }

        let records: Vec<ExperimentRecord> = fs::read_to_string(dir.join("experiments.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 3);
        let first = &records[0];
        assert_eq!(first.spec, spec());
        assert_eq!(first.code_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(first.costs, "Tiered Fee Model (Taker: 0.25%, Slip: 0.1%)");
        assert_eq!(first.return_pct, dec!(-1));
        assert!(
            first
                .parameters
                .get("trailing_stop_atr_multiplier")
                .is_some()
        );
        // Repeating a run is not a new variant; changing its costs is.
        assert_eq!(records[0].variant, records[1].variant);
        assert_ne!(records[0].variant, records[2].variant);
        assert_ne!(records[0].id, records[1].id);

        let details = fs::read(dir.join(format!("experiments/{}.json", first.id))).unwrap();
        let details: serde_json::Value = serde_json::from_slice(&details).unwrap();
        assert_eq!(details["daily_equity"].as_array().unwrap().len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }
}
