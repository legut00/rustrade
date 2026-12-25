use anyhow::Context;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use clap::{Parser, Subcommand};
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;
use rustrade::application::agents::analyst_config::AnalystConfig;
use rustrade::application::benchmarking::engine::BenchmarkEngine;
use rustrade::config::AssetClass;
use rustrade::domain::config::StrategyConfig;
use rustrade::domain::ports::MarketDataService;
use rustrade::domain::risk::risk_config::RiskConfig;
use rustrade::domain::trading::types::normalize_crypto_symbol;
use rustrade::infrastructure::alpaca::AlpacaMarketDataService;
use rustrade::infrastructure::persistence::market_history::{
    self, MarketHistory, StoredMarketData,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One benchmark window: (label, start_dt, end_dt).
type PeriodWindow = (String, DateTime<Utc>, DateTime<Utc>);

/// Build AnalystConfig from OptimalParameters (from ~/.rustrade) and apply risk appetite for the score.
fn optimal_params_to_analyst_config(
    params: &OptimalParameters,
    score: u8,
) -> anyhow::Result<AnalystConfig> {
    let appetite = RiskAppetite::new(score).context("risk score must be 1-9")?;
    let mut cfg = AnalystConfig {
        strategy: StrategyConfig {
            fast_sma_period: params.fast_sma_period,
            slow_sma_period: params.slow_sma_period,
            rsi_threshold: params.rsi_threshold,
            trailing_stop_atr_multiplier: params.trailing_stop_atr_multiplier,
            trend_divergence_threshold: params.trend_divergence_threshold,
            snn_activation_threshold: rust_decimal_macros::dec!(0.8),
            snn_surrogate_model_path: "models/snn/snn_surrogate_model.json".to_string(),
            snn_surrogate_window_size: 50,
            ..StrategyConfig::default()
        },
        risk: RiskConfig {
            order_cooldown_seconds: params.order_cooldown_seconds,
            ..RiskConfig::default()
        },
        ..AnalystConfig::default()
    };
    cfg.apply_risk_appetite(&appetite);
    Ok(cfg)
}

/// Parse --risk-levels "2,5,8" into Vec<u8>. Scores must be in 1..=9.
fn parse_risk_levels(s: &str) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    for part in s.split(',').map(|x| x.trim()) {
        let score: u8 = part
            .parse()
            .context("risk-levels must be comma-separated integers")?;
        if !(1..=9).contains(&score) {
            anyhow::bail!("Risk score must be between 1 and 9, got: {}", score);
        }
        out.push(score);
    }
    Ok(out)
}

/// Parse --periods "start1:end1,start2:end2" into (label, start_dt, end_dt) using same time-of-day as benchmark.
fn parse_periods(s: &str, is_crypto: bool) -> anyhow::Result<Vec<PeriodWindow>> {
    let (start_h, start_m, start_s) = if is_crypto { (0, 0, 0) } else { (14, 30, 0) };
    let (end_h, end_m, end_s) = if is_crypto { (23, 59, 59) } else { (21, 0, 0) };
    let mut out = Vec::new();
    for part in s.split(',').map(|x| x.trim()) {
        let mut split = part.split(':');
        let start_str = split
            .next()
            .context("period segment must be start:end")?
            .trim();
        let end_str = split
            .next()
            .context("period segment must be start:end")?
            .trim();
        let start_date = NaiveDate::parse_from_str(start_str, "%Y-%m-%d")?;
        let end_date = NaiveDate::parse_from_str(end_str, "%Y-%m-%d")?;
        let start_dt = Utc.from_utc_datetime(
            &start_date
                .and_hms_opt(start_h, start_m, start_s)
                .context("invalid start time")?,
        );
        let end_dt = Utc.from_utc_datetime(
            &end_date
                .and_hms_opt(end_h, end_m, end_s)
                .context("invalid end time")?,
        );
        let label = format!("{} to {}", start_str, end_str);
        out.push((label, start_dt, end_dt));
    }
    Ok(out)
}
use rustrade::application::benchmarking::experiments::{ExperimentRegistry, ExperimentSpec};
use rustrade::application::benchmarking::reporting::{
    BenchmarkReporter, BenchmarkResultEntry, convert_backtest_result,
};
use rustrade::application::optimization::optimizer::OptimizationResult;
use rustrade::application::optimization::simulator::BacktestResult;
use rustrade::config::StrategyMode;
use rustrade::domain::risk::optimal_parameters::{AssetType, OptimalParameters};
use rustrade::domain::risk::risk_appetite::RiskAppetite;
use rustrade::infrastructure::optimal_parameters_persistence::OptimalParametersPersistence;
use std::str::FromStr;

const OUTPUT_DIR: &str = "benchmark_results";

/// Where historical prices come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PriceSource {
    /// Alpaca API, downloaded on every run.
    Alpaca,
    /// Binance candles stored by `market_data import`.
    Binance,
}

impl std::fmt::Display for PriceSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Alpaca => "alpaca",
            Self::Binance => "binance",
        })
    }
}

/// Registers a finished backtest and turns it into a report line.
struct Recorder {
    registry: ExperimentRegistry,
    timeframe: String,
    signal_source: PriceSource,
    execution_source: PriceSource,
}

impl Recorder {
    fn new(timeframe: &str, signal_source: PriceSource, execution_source: PriceSource) -> Self {
        Self {
            registry: ExperimentRegistry::new(OUTPUT_DIR),
            timeframe: timeframe.to_string(),
            signal_source,
            execution_source,
        }
    }

    fn record(
        &self,
        result: &BacktestResult,
        config: &AnalystConfig,
        (symbol, strategy): (&str, &str),
        (window, start, end): (&str, DateTime<Utc>, DateTime<Utc>),
    ) -> anyhow::Result<BenchmarkResultEntry> {
        let record = self.registry.record(
            ExperimentSpec {
                symbol: symbol.to_string(),
                strategy: strategy.to_string(),
                timeframe: self.timeframe.clone(),
                signal_source: self.signal_source.to_string(),
                execution_source: self.execution_source.to_string(),
                start,
                end,
            },
            config,
            result,
        )?;
        println!("🧪 Experiment {} (variant {})", record.id, record.variant);
        if let Some(audit) = &record.source_audit {
            println!(
                "   Sources: {} candles checked, {} diverged, {} missing, {} buys discarded",
                audit.checked, audit.diverged, audit.missing, audit.discarded_entries
            );
        }
        Ok(convert_backtest_result(result, symbol, strategy, window))
    }
}

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Standard benchmark run
    Run(Box<RunArgs>),

    /// Matrix benchmark (Parameter Grid Search)
    Matrix {
        /// Symbol to test
        #[arg(short, long, default_value = "NVDA")]
        symbol: String,
    },
    /// Verify benchmark (Regression Tests)
    Verify,
}

#[derive(Parser, Debug, Clone)]
pub struct RunArgs {
    /// Symbol(s) to benchmark (comma separated)
    #[arg(short, long, default_value = "TSLA")]
    pub symbols: String,

    /// Start date (YYYY-MM-DD)
    #[arg(long, default_value = "2024-12-20")]
    pub start: String,

    /// End date (YYYY-MM-DD)
    #[arg(long)]
    pub end: Option<String>,

    /// Lookback days (if end date not specified)
    #[arg(short, long, default_value = "30")]
    pub days: i64,

    /// Strategy to use
    #[arg(long, default_value = "smc")]
    pub strategy: String,

    /// Run in parallel
    #[arg(short, long)]
    pub parallel: bool,

    /// Risk Score (1-10)
    #[arg(short, long, default_value = "5")]
    pub risk: u8,

    /// Asset class (stock or crypto)
    #[arg(long, default_value = "stock")]
    pub asset_class: String,

    /// JSON file from optimize (e.g. optimization_results.json), or "rustrade" to use ~/.rustrade/optimal_parameters.json. Uses best params and runs benchmark with them.
    #[arg(long)]
    pub params_file: Option<String>,

    /// Multiple periods for benchmark (only with params-file). Comma-separated "start:end" (e.g. "2024-01-01:2024-03-31,2024-04-01:2024-06-30").
    #[arg(long)]
    pub periods: Option<String>,

    /// Multiple risk appetites (1-9). Comma-separated (e.g. "2,5,8"). When set, benchmark runs for each risk level; report shows Strategy e.g. "Ensemble Risk-5".
    #[arg(long)]
    pub risk_levels: Option<String>,

    /// SNN Activation Threshold Override
    #[arg(long)]
    pub snn_threshold: Option<f64>,

    /// SNN Encoder Threshold Override (Delta percentage)
    #[arg(long)]
    pub snn_encoder_threshold: Option<f64>,

    /// Commission as a fraction of the traded value (e.g. 0.0025 for 0.25%). Applies to the
    /// trade filters, the simulator and the execution. Default: the asset class costs.
    #[arg(long)]
    pub fee_pct: Option<Decimal>,

    /// Slippage as a fraction of the price (e.g. 0.001 for 0.1%). Default: SLIPPAGE_PCT.
    #[arg(long)]
    pub slippage_pct: Option<Decimal>,

    /// ATR Multiplier override
    #[arg(long)]
    pub atr_multiplier: Option<f64>,

    /// Take Profit Percentage override (e.g. 0.1 for 10%)
    #[arg(long)]
    pub take_profit_pct: Option<f64>,

    /// Timeframe for data fetching (e.g. 1Min, 15Min, 1Day)
    #[arg(long, default_value = "1Min")]
    pub timeframe: String,

    /// Source of the candles that produce the signals.
    #[arg(long, value_enum, default_value_t = PriceSource::Alpaca)]
    pub signal_source: PriceSource,

    /// Source of the prices at which orders fill. Default: the signal source.
    #[arg(long, value_enum)]
    pub execution_source: Option<PriceSource>,

    /// File with the candles stored by `market_data import`.
    #[arg(long, default_value = market_history::DEFAULT_PATH)]
    pub history: PathBuf,
}

fn load_env() {
    if dotenvy::from_filename(".env.benchmark").is_err() {
        dotenvy::dotenv().ok();
    }
}

async fn open_market(
    source: PriceSource,
    asset_class: AssetClass,
    history: &Path,
) -> anyhow::Result<Arc<dyn MarketDataService>> {
    Ok(match source {
        PriceSource::Alpaca => Arc::new(AlpacaMarketDataService::for_research(asset_class)?),
        PriceSource::Binance => {
            anyhow::ensure!(
                history.exists(),
                "{} does not exist, run `market_data import` first",
                history.display()
            );
            let store = Arc::new(MarketHistory::open(history).await?);
            Arc::new(StoredMarketData::new(store, &source.to_string()))
        }
    })
}

async fn create_benchmark_engine(
    asset_class_str: &str,
    signal_source: PriceSource,
    execution_source: PriceSource,
    history: &Path,
) -> anyhow::Result<BenchmarkEngine> {
    load_env();
    let base_config =
        rustrade::config::Config::from_env().context("Failed to load config from env")?;
    let asset_class = AssetClass::from_str(asset_class_str).unwrap_or(AssetClass::Stock);

    let signals = open_market(signal_source, asset_class, history).await?;
    let engine = BenchmarkEngine::new(signals, base_config);
    if execution_source == signal_source {
        return Ok(engine);
    }
    let execution = open_market(execution_source, asset_class, history).await?;
    Ok(engine.with_execution_market(execution))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Setup logging
    let subscriber = tracing_subscriber::FmtSubscriber::builder()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .finish();
    tracing::subscriber::set_global_default(subscriber).ok();

    let cli = Cli::parse();
    let reporter = BenchmarkReporter::new(OUTPUT_DIR);

    match cli.command {
        Commands::Run(args) => {
            let RunArgs {
                symbols,
                start,
                end,
                days,
                strategy,
                parallel,
                risk,
                asset_class,
                params_file,
                periods,
                risk_levels,
                snn_threshold,
                snn_encoder_threshold,
                fee_pct,
                slippage_pct,
                atr_multiplier,
                take_profit_pct,
                timeframe,
                signal_source,
                execution_source,
                history,
            } = *args;
            let execution_source = execution_source.unwrap_or(signal_source);
            unsafe {
                std::env::set_var("ASSET_CLASS", &asset_class);
            }

            let engine =
                create_benchmark_engine(&asset_class, signal_source, execution_source, &history)
                    .await?;
            for cost in [fee_pct, slippage_pct].into_iter().flatten() {
                if !(Decimal::ZERO..Decimal::ONE).contains(&cost) {
                    anyhow::bail!("costs must be fractions between 0 and 1, got: {cost}");
                }
            }
            let fee_model = engine
                .base_config
                .create_fee_model_with(fee_pct, slippage_pct);
            println!("Costs: {}", fee_model.description());
            let recorder = Recorder::new(&timeframe, signal_source, execution_source);

            let mut symbol_list: Vec<String> =
                symbols.split(',').map(|s| s.trim().to_string()).collect();

            // Normalize crypto symbols
            if asset_class.to_lowercase() == "crypto" {
                symbol_list = symbol_list
                    .into_iter()
                    .map(|s| {
                        if !s.contains('/') {
                            normalize_crypto_symbol(&s).unwrap_or(s)
                        } else {
                            s
                        }
                    })
                    .collect();
            }
            let start_date = NaiveDate::parse_from_str(&start, "%Y-%m-%d")?;
            let is_crypto = asset_class.to_lowercase() == "crypto";
            let (start_h, start_m, start_s) = if is_crypto { (0, 0, 0) } else { (14, 30, 0) };
            let (end_h, end_m, end_s) = if is_crypto { (23, 59, 59) } else { (21, 0, 0) };

            let start_dt = Utc.from_utc_datetime(
                &start_date
                    .and_hms_opt(start_h, start_m, start_s)
                    .context("invalid start time")?,
            );
            let end_dt = if let Some(e) = &end {
                let end_date = NaiveDate::parse_from_str(e, "%Y-%m-%d")?;
                Utc.from_utc_datetime(
                    &end_date
                        .and_hms_opt(end_h, end_m, end_s)
                        .context("invalid end time")?,
                )
            } else {
                start_dt + chrono::Duration::days(days)
            };

            let mut results = Vec::new();

            if let Some(ref path) = params_file {
                if path == "rustrade" {
                    // Benchmark using params from ~/.rustrade/optimal_parameters.json
                    let persist = OptimalParametersPersistence::new()
                        .context("Failed to open ~/.rustrade (optimal_parameters.json)")?;
                    let asset_type = if asset_class.to_lowercase().as_str() == "crypto" {
                        AssetType::Crypto
                    } else {
                        AssetType::Stock
                    };
                    let period_list: Vec<PeriodWindow> = if let Some(ref p) = periods {
                        parse_periods(p, is_crypto)?
                    } else {
                        vec![(
                            format!("{} to {}", start, end_dt.date_naive()),
                            start_dt,
                            end_dt,
                        )]
                    };
                    let risk_list: Vec<u8> = if let Some(ref r) = risk_levels {
                        parse_risk_levels(r)?
                    } else {
                        vec![risk.clamp(1, 9)]
                    };
                    println!("{}", "=".repeat(80));
                    println!("🚀 BENCHMARK WITH OPTIMALS FROM ~/.rustrade");
                    println!("Symbols: {:?}", symbol_list);
                    println!("Periods: {} window(s)", period_list.len());
                    println!("Risk level(s): {:?}", risk_list);
                    println!("{}", "=".repeat(80));
                    for (period_label, start_p, end_p) in &period_list {
                        for score in &risk_list {
                            let params = persist
                                .get_for_risk_score(*score, asset_type)
                                .ok()
                                .flatten()
                                .context(format!(
                                    "No optimal params for risk {} in ~/.rustrade. Run: cargo run --bin optimize -- run --risk-score {}",
                                    score, score
                                ))?;
                            let mut config = optimal_params_to_analyst_config(&params, *score)?;
                            config.fee_model = fee_model.clone();
                            let strategy_label = format!("Optimal Risk-{}", score);
                            println!("\n📅 Period: {} Risk-{}", period_label, score);
                            for sym in &symbol_list {
                                match engine
                                    .run_single_with_config(
                                        sym,
                                        *start_p,
                                        *end_p,
                                        config.clone(),
                                        &timeframe,
                                    )
                                    .await
                                {
                                    Ok(res) => {
                                        results.push(recorder.record(
                                            &res,
                                            &config,
                                            (sym, &strategy_label),
                                            (period_label, *start_p, *end_p),
                                        )?);
                                    }
                                    Err(e) => {
                                        println!("❌ Error for {} ({}): {}", sym, period_label, e);
                                    }
                                }
                            }
                        }
                    }
                } else {
                    // Benchmark using best params from optimization JSON file
                    let content = std::fs::read_to_string(path)
                        .context(format!("Failed to read params file: {}", path))?;
                    let mut opt_results: Vec<OptimizationResult> = serde_json::from_str(&content)
                        .context(
                        "Failed to parse optimization JSON (expected array of OptimizationResult)",
                    )?;
                    if opt_results.is_empty() {
                        anyhow::bail!("Params file contains no results");
                    }
                    opt_results.sort_by(|a, b| {
                        b.objective_score
                            .partial_cmp(&a.objective_score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                    let global_best = &opt_results[0];

                    // Best config for a given risk: use result with matching risk_score if any, else global best + apply_risk_appetite.
                    let best_config_for_risk = |score: u8| -> anyhow::Result<AnalystConfig> {
                        let with_score: Vec<&OptimizationResult> = opt_results
                            .iter()
                            .filter(|r| r.risk_score == Some(score))
                            .collect();
                        if with_score.is_empty() {
                            let mut cfg = global_best.params.clone();
                            let appetite = RiskAppetite::new(score)
                                .context("risk score in list should be 1-9")?;
                            cfg.apply_risk_appetite(&appetite);
                            Ok(cfg)
                        } else {
                            let best = with_score
                                .into_iter()
                                .max_by(|a, b| {
                                    a.objective_score
                                        .partial_cmp(&b.objective_score)
                                        .unwrap_or(std::cmp::Ordering::Equal)
                                })
                                .context("No optimization result found in sub-selection")?;
                            Ok(best.params.clone())
                        }
                    };

                    let period_list: Vec<PeriodWindow> = if let Some(ref p) = periods {
                        parse_periods(p, is_crypto)?
                    } else {
                        vec![(
                            format!("{} to {}", start, end_dt.date_naive()),
                            start_dt,
                            end_dt,
                        )]
                    };

                    // When no --risk-levels, apply single --risk so optimized params are adapted to that risk.
                    let risk_list: Vec<u8> = if let Some(ref r) = risk_levels {
                        parse_risk_levels(r)?
                    } else {
                        vec![risk.clamp(1, 9)]
                    };

                    println!("{}", "=".repeat(80));
                    println!("🚀 BENCHMARK WITH OPTIMIZATION PARAMS");
                    println!("Params file: {}", path);
                    println!("Symbols: {:?}", symbol_list);
                    println!("Periods: {} window(s)", period_list.len());
                    println!("Risk level(s): {:?} (params adapted to risk)", risk_list);
                    println!(
                        "Config (global best): {:?} (fast={}, slow={}, rsi={:.0})",
                        global_best.params.strategy.strategy_mode,
                        global_best.params.strategy.fast_sma_period,
                        global_best.params.strategy.slow_sma_period,
                        global_best.params.strategy.rsi_threshold
                    );
                    println!("{}", "=".repeat(80));

                    let risks_to_run: Vec<Option<u8>> =
                        risk_list.into_iter().map(Some).collect::<Vec<_>>();

                    for (period_label, start_p, end_p) in &period_list {
                        for risk_opt in &risks_to_run {
                            let (mut config, strategy_label) = match risk_opt {
                                None => (
                                    global_best.params.clone(),
                                    format!("{:?}", global_best.params.strategy.strategy_mode),
                                ),
                                Some(score) => {
                                    let cfg = best_config_for_risk(*score)?;
                                    (
                                        cfg,
                                        format!(
                                            "{:?} Risk-{}",
                                            global_best.params.strategy.strategy_mode, score
                                        ),
                                    )
                                }
                            };
                            // Fee models are not stored in the params file.
                            config.fee_model = fee_model.clone();
                            let risk_suffix =
                                risk_opt.map(|s| format!(" Risk-{}", s)).unwrap_or_default();
                            println!("\n📅 Period: {}{}", period_label, risk_suffix);
                            for sym in &symbol_list {
                                match engine
                                    .run_single_with_config(
                                        sym,
                                        *start_p,
                                        *end_p,
                                        config.clone(),
                                        &timeframe,
                                    )
                                    .await
                                {
                                    Ok(res) => {
                                        results.push(recorder.record(
                                            &res,
                                            &config,
                                            (sym, &strategy_label),
                                            (period_label, *start_p, *end_p),
                                        )?);
                                    }
                                    Err(e) => {
                                        println!("❌ Error for {} ({}): {}", sym, period_label, e);
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                let strat_mode = StrategyMode::from_str(&strategy).unwrap_or(StrategyMode::SMC);
                let run_risk_list: Vec<u8> = if let Some(ref r) = risk_levels {
                    parse_risk_levels(r)?
                } else {
                    vec![risk]
                };
                let period_label = format!("{} to {}", start, end_dt.date_naive());

                println!("{}", "=".repeat(80));
                println!("🚀 RUNNING BENCHMARK");
                println!("Symbols: {:?}", symbol_list);
                println!("Period: {} to {}", start_dt, end_dt);
                println!("Strategy: {:?}", strat_mode);
                println!("Risk level(s): {:?}", run_risk_list);
                println!("{}", "=".repeat(80));

                for risk_score in &run_risk_list {
                    let strategy_label = format!("{:?} Risk-{}", strat_mode, risk_score);

                    // Apply SNN overrides if provided
                    let mut app_config = engine.base_config.clone();
                    app_config.strategy.strategy_mode = strat_mode;
                    if let Some(d) = snn_threshold.and_then(Decimal::from_f64) {
                        app_config.strategy.snn_activation_threshold = d;
                    }
                    if let Some(d) = snn_encoder_threshold.and_then(Decimal::from_f64) {
                        app_config.strategy.snn_encoder_threshold = d;
                    }
                    if std::env::var("ENSEMBLE_INCLUDE_SNN").unwrap_or_default() == "true" {
                        app_config.strategy.ensemble_include_snn = true;
                    }
                    if let Some(score) = risk_score.to_owned().into() {
                        app_config.strategy.risk_appetite_score = Some(score);
                    }

                    let mut config: AnalystConfig = app_config.clone().into();

                    if let Ok(appetite) = RiskAppetite::new(*risk_score) {
                        config.apply_risk_appetite(&appetite);
                    }

                    // Apply Overrides AFTER risk appetite to ensure they persist
                    if let Some(m) = atr_multiplier {
                        config.strategy.trailing_stop_atr_multiplier =
                            Decimal::from_f64(m).context("invalid atr_multiplier float")?;
                    }
                    if let Some(tp) = take_profit_pct {
                        config.strategy.take_profit_pct =
                            Decimal::from_f64(tp).context("invalid take_profit_pct float")?;
                    }
                    config.fee_model = fee_model.clone();

                    let runs: Vec<(String, anyhow::Result<BacktestResult>)> =
                        if parallel && symbol_list.len() > 1 {
                            engine
                                .run_parallel(
                                    symbol_list.clone(),
                                    start_dt,
                                    end_dt,
                                    config.clone(),
                                    &timeframe,
                                )
                                .await
                                .into_iter()
                                .map(|run| (run.symbol, run.result.map_err(anyhow::Error::msg)))
                                .collect()
                        } else {
                            let mut runs = Vec::new();
                            for sym in &symbol_list {
                                let run = engine
                                    .run_single_with_config(
                                        sym,
                                        start_dt,
                                        end_dt,
                                        config.clone(),
                                        &timeframe,
                                    )
                                    .await;
                                runs.push((sym.clone(), run));
                            }
                            runs
                        };
                    for (sym, run) in runs {
                        match run {
                            Ok(res) => results.push(recorder.record(
                                &res,
                                &config,
                                (&sym, &strategy_label),
                                (&period_label, start_dt, end_dt),
                            )?),
                            Err(e) => {
                                println!("❌ Error for {} (Risk-{}): {}", sym, risk_score, e)
                            }
                        }
                    }
                }
            }

            reporter.print_summary(&results);
            let report_label = params_file
                .as_ref()
                .map(|_| format!("Optimized {}", start))
                .unwrap_or_else(|| format!("Run {} {}", strategy, start));
            reporter.generate_report(&results, &report_label);
        }
        Commands::Matrix { symbol: _ } => {
            println!("🔬 RUNNING EXPANDED MATRIX BENCHMARK");
            let engine = create_benchmark_engine(
                "stock",
                PriceSource::Alpaca,
                PriceSource::Alpaca,
                Path::new(market_history::DEFAULT_PATH),
            )
            .await?;
            let recorder = Recorder::new("1Min", PriceSource::Alpaca, PriceSource::Alpaca);

            // Define Symbols
            let symbols = vec!["TSLA", "NVDA", "AAPL", "AMD", "MSFT"];

            // Define Periods based on available data
            let periods = vec![
                (
                    "Dec 2024",
                    Utc.with_ymd_and_hms(2024, 12, 20, 14, 30, 0).unwrap(),
                    Utc.with_ymd_and_hms(2024, 12, 31, 21, 0, 0).unwrap(),
                ),
                (
                    "Jan 2025",
                    Utc.with_ymd_and_hms(2025, 1, 1, 14, 30, 0).unwrap(),
                    Utc.with_ymd_and_hms(2025, 1, 19, 21, 0, 0).unwrap(),
                ),
            ];

            let strategies = vec![
                StrategyMode::ZScoreMR,
                StrategyMode::RegimeAdaptive,
                StrategyMode::SMC,
                StrategyMode::StatMomentum,
                StrategyMode::OrderFlow,
                StrategyMode::ML,
                StrategyMode::Ensemble,
            ];
            // Testing Risk Sensitivity: Conservative (2), Neutral (5), Aggressive (8)
            let risks = vec![2, 5, 8];

            let mut results = Vec::new();

            for symbol in &symbols {
                println!("\n📦 SYMBOL: {}", symbol);
                for (period_name, start, end) in &periods {
                    println!(
                        "  📅 Period: {} ({} to {})",
                        period_name,
                        start.date_naive(),
                        end.date_naive()
                    );
                    for strat in &strategies {
                        for risk in &risks {
                            print!("    👉 {:?}... ", strat);
                            let config = engine.config_for(*strat, Some(*risk));
                            match engine
                                .run_single_with_config(
                                    symbol,
                                    *start,
                                    *end,
                                    config.clone(),
                                    "1Min",
                                )
                                .await
                            {
                                Ok(res) => {
                                    let entry = recorder.record(
                                        &res,
                                        &config,
                                        (symbol, &format!("{:?} Risk-{}", strat, risk)),
                                        (period_name, *start, *end),
                                    )?;
                                    println!("Done. {:.2}%", entry.return_pct.round_dp(2));
                                    results.push(entry);
                                }
                                Err(e) => println!("Error: {}", e),
                            }
                        }
                    }
                }
            }
            reporter.print_summary(&results);
            reporter.generate_report(&results, "Matrix_Expanded");
        }
        Commands::Verify => {
            println!("✅ RUNNING VERIFICATION SUITE");
            let engine = create_benchmark_engine(
                "stock",
                PriceSource::Alpaca,
                PriceSource::Alpaca,
                Path::new(market_history::DEFAULT_PATH),
            )
            .await?;
            let recorder = Recorder::new("1Min", PriceSource::Alpaca, PriceSource::Alpaca);
            let start = Utc.with_ymd_and_hms(2024, 1, 1, 14, 30, 0).unwrap();
            let end = Utc.with_ymd_and_hms(2024, 6, 30, 21, 0, 0).unwrap();
            let symbol = "NVDA";

            let scenarios = vec![
                (StrategyMode::ZScoreMR, 8, "Risk-8 ZScoreMR"),
                (StrategyMode::SMC, 8, "Risk-8 SMC"),
            ];

            let mut results = Vec::new();
            for (strat, risk, label) in scenarios {
                let config = engine.config_for(strat, Some(risk));
                match engine
                    .run_single_with_config(symbol, start, end, config.clone(), "1Min")
                    .await
                {
                    Ok(res) => results.push(recorder.record(
                        &res,
                        &config,
                        (symbol, label),
                        ("2024 H1", start, end),
                    )?),
                    Err(e) => println!("Error: {}", e),
                }
            }
            reporter.print_summary(&results);
            reporter.generate_report(&results, "Verification");
        }
    }

    Ok(())
}
