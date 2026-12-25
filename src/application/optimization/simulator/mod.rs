pub mod engine;
pub mod helpers;
pub mod result;

use crate::application::agents::analyst_config::AnalystConfig;
use crate::domain::ports::{ExecutionService, MarketDataService};
use crate::domain::trading::types::Candle;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::sync::Arc;

pub use helpers::InMemoryCandleRepository;
pub use result::{BacktestResult, SourceAudit};

pub struct Simulator {
    pub(crate) market_data: Arc<dyn MarketDataService>,
    pub(crate) execution_service: Arc<dyn ExecutionService>,
    pub(crate) config: AnalystConfig,
    execution_market: Option<Arc<dyn MarketDataService>>,
}

impl Simulator {
    pub fn new(
        market_data: Arc<dyn MarketDataService>,
        execution_service: Arc<dyn ExecutionService>,
        config: AnalystConfig,
    ) -> Self {
        Self {
            market_data,
            execution_service,
            config,
            execution_market: None,
        }
    }

    /// Fill and value the orders with the prices of this market, and keep the first one for
    /// the signals.
    pub fn with_execution_market(mut self, market: Option<Arc<dyn MarketDataService>>) -> Self {
        self.execution_market = market;
        self
    }

    pub async fn run(
        &self,
        symbol: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        timeframe: &str,
    ) -> Result<BacktestResult> {
        self.run_multi_asset(&[symbol.to_string()], start, end, timeframe)
            .await
    }

    pub async fn run_multi_asset(
        &self,
        symbols: &[String],
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        timeframe: &str,
    ) -> Result<BacktestResult> {
        if symbols.is_empty() {
            anyhow::bail!("Simulator: no symbols provided for run_multi_asset");
        }

        let signals = fetch_bars(&self.market_data, symbols, start, end, timeframe).await?;
        let execution = match &self.execution_market {
            Some(market) => Some(fetch_bars(market, symbols, start, end, timeframe).await?),
            None => None,
        };
        self.run_with_sources(symbols, &signals, execution.as_deref(), start, end, None)
            .await
    }
}

/// Bars of all the symbols, in chronological order.
async fn fetch_bars(
    market: &Arc<dyn MarketDataService>,
    symbols: &[String],
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    timeframe: &str,
) -> Result<Vec<Candle>> {
    let requests = symbols.iter().map(|symbol| async move {
        market
            .get_historical_bars(symbol, start, end, timeframe)
            .await
            .with_context(|| format!("Failed to fetch historical bars for {symbol}"))
    });
    let mut bars = futures::future::try_join_all(requests).await?.concat();
    bars.sort_by_key(|bar| bar.timestamp);
    Ok(bars)
}
