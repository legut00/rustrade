use crate::application::agents::analyst::{Analyst, AnalystDependencies};
use crate::application::optimization::simulator::helpers::{
    candle_timeframe, compare_to_benchmark,
};
use crate::application::optimization::simulator::{
    BacktestResult, InMemoryCandleRepository, Simulator,
};
use crate::domain::performance::ledger::{EquityCurve, Fill, Ledger};
use crate::domain::performance::stats::Stats;
use crate::domain::ports::OrderUpdate;
use crate::domain::trading::types::{
    Candle, Order, OrderSide, OrderStatus, OrderType, Trade, TradeProposal,
};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

/// Trading stops for the rest of the run once this much of the initial capital is lost.
const MAX_LOSS_PCT: Decimal = dec!(50);
/// Largest difference tolerated between the ledger and the execution service, in cash.
const CASH_TOLERANCE: Decimal = dec!(0.01);

/// What a run produced, before comparing it with buy and hold or a benchmark.
struct SimulationOutcome {
    initial_equity: Decimal,
    final_equity: Decimal,
    fills: Vec<Order>,
    closed_trades: Vec<Trade>,
    total_fees: Decimal,
    max_drawdown_pct: Decimal,
    daily_equity: Vec<(i64, Decimal)>,
}

impl Simulator {
    async fn build_analyst(
        &self,
        bars: &[Candle],
        proposal_tx: mpsc::Sender<TradeProposal>,
    ) -> Result<Analyst> {
        use crate::application::monitoring::agent_status::AgentStatusRegistry;
        use crate::application::monitoring::connection_health_service::{
            ConnectionHealthService, ConnectionStatus,
        };

        // The simulator drives the analyst directly, so its input channels stay unused.
        let (_market_tx, market_rx) = mpsc::channel(1);
        let (_cmd_tx, cmd_rx) = mpsc::channel(1);
        let health = Arc::new(ConnectionHealthService::new());
        health
            .set_market_data_status(
                ConnectionStatus::Online,
                Some("Simulation Started".to_string()),
            )
            .await;
        let strategy = crate::application::strategies::StrategyFactory::create(
            self.config.strategy.strategy_mode,
            &self.config,
        );
        let timeframe = candle_timeframe(bars).unwrap_or(self.config.strategy.primary_timeframe);

        Ok(Analyst::new(
            market_rx,
            cmd_rx,
            proposal_tx,
            self.config.clone(),
            strategy,
            AnalystDependencies {
                execution_service: self.execution_service.clone(),
                market_service: self.market_data.clone(),
                candle_repository: Some(Arc::new(InMemoryCandleRepository::new(bars.to_vec()))),
                strategy_repository: None,
                win_rate_provider: None,
                ui_candle_tx: None,
                spread_cache: Arc::new(
                    crate::application::market_data::spread_cache::SpreadCache::new(),
                ),
                connection_health_service: health,
                agent_registry: Arc::new(AgentStatusRegistry::new(
                    crate::infrastructure::observability::Metrics::new()?,
                )),
            },
        )
        .with_candle_timeframe(timeframe))
    }

    /// Run the bars one by one, in order:
    ///
    /// 1. orders decided on earlier bars fill at the open of this one;
    /// 2. equity is marked at the close;
    /// 3. the analyst sees the closed bar, and its proposals wait for the next bar of
    ///    their symbol.
    ///
    /// A proposal made on the last bar is never filled.
    async fn run_simulation(&self, bars: &[Candle]) -> Result<SimulationOutcome> {
        if bars.windows(2).any(|w| w[0].timestamp > w[1].timestamp) {
            bail!("Simulator: bars are not in chronological order");
        }
        let first = bars.first().context("Simulator: no bars to simulate")?;
        let portfolio = self.execution_service.get_portfolio().await?;
        let initial_equity = portfolio.cash;
        if initial_equity <= Decimal::ZERO {
            bail!("Simulator: initial cash is {initial_equity}");
        }
        if portfolio.positions.values().any(|p| !p.quantity.is_zero()) {
            bail!("Simulator: the initial portfolio must not hold positions");
        }

        let (proposal_tx, mut proposal_rx) = mpsc::channel(100);
        let mut analyst = self.build_analyst(bars, proposal_tx).await?;
        let mut updates = self.execution_service.subscribe_order_updates().await?;

        let mut ledger = Ledger::new(initial_equity);
        let mut curve = EquityCurve::new(first.timestamp, initial_equity);
        let mut fills = Vec::new();
        let mut waiting: Vec<TradeProposal> = Vec::new();
        let mut closes: BTreeMap<String, Decimal> = BTreeMap::new();
        let mut final_equity = initial_equity;
        let mut halted = false;

        for group in bars.chunk_by(|a, b| a.timestamp == b.timestamp) {
            for bar in group {
                let (due, later): (Vec<_>, Vec<_>) =
                    waiting.into_iter().partition(|p| p.symbol == bar.symbol);
                waiting = later;
                for proposal in due {
                    let Some((order, fill)) = self
                        .fill_at_open(&proposal, bar, &mut updates, &mut analyst)
                        .await?
                    else {
                        continue;
                    };
                    ledger.apply(&fill)?;
                    fills.push(order);
                }
                closes.insert(bar.symbol.clone(), bar.close);
            }

            final_equity = ledger.equity(&closes)?;
            curve.record(group[0].timestamp, final_equity);
            if halted {
                continue;
            }
            let loss_pct = (initial_equity - final_equity) / initial_equity * dec!(100);
            if loss_pct > MAX_LOSS_PCT {
                info!("Simulator: CIRCUIT BREAKER, {loss_pct:.2}% lost. Halting trading.");
                halted = true;
                waiting.clear();
                continue;
            }

            for bar in group {
                analyst.process_candle(bar.clone()).await;
                while let Ok(proposal) = proposal_rx.try_recv() {
                    waiting.push(proposal);
                }
            }
        }

        let cash = self.execution_service.get_portfolio().await?.cash;
        if (cash - ledger.cash()).abs() > CASH_TOLERANCE {
            bail!(
                "Simulator: accounting mismatch, the ledger has {} in cash and the execution service {}",
                ledger.cash(),
                cash
            );
        }

        Ok(SimulationOutcome {
            initial_equity,
            final_equity,
            fills,
            total_fees: ledger.total_fees(),
            closed_trades: ledger.into_closed_trades(),
            max_drawdown_pct: curve.max_drawdown_pct(),
            daily_equity: curve.into_daily(),
        })
    }

    /// Execute a proposal at the open of `bar`, slippage included, and return what was
    /// really filled. `None` when the execution service rejects the order.
    async fn fill_at_open(
        &self,
        proposal: &TradeProposal,
        bar: &Candle,
        updates: &mut broadcast::Receiver<OrderUpdate>,
        analyst: &mut Analyst,
    ) -> Result<Option<(Order, Fill)>> {
        let slippage = self
            .config
            .fee_model
            .calculate_cost(Decimal::ONE, bar.open, proposal.side)
            .slippage_cost;
        let order = Order {
            id: uuid::Uuid::new_v4().to_string(),
            symbol: proposal.symbol.clone(),
            side: proposal.side,
            price: match proposal.side {
                OrderSide::Buy => bar.open + slippage,
                OrderSide::Sell => bar.open - slippage,
            },
            quantity: proposal.quantity,
            order_type: OrderType::Market,
            status: OrderStatus::Filled,
            timestamp: bar.timestamp,
            correlation_id: proposal.correlation_id.clone(),
            stop_loss: proposal.stop_loss,
        };

        if let Err(e) = self.execution_service.execute(&order).await {
            warn!("Simulator: order {} was not executed: {e}", order.id);
            return Ok(None);
        }

        let mut executed = None;
        while let Ok(update) = updates.try_recv() {
            if update.order_id == order.id && update.status == OrderStatus::Filled {
                let price = update.filled_avg_price.unwrap_or(order.price);
                let fill = Fill {
                    order_id: order.id.clone(),
                    symbol: order.symbol.clone(),
                    side: order.side,
                    quantity: update.filled_qty,
                    price,
                    fee: update.fees.context("Simulator: fill without fees")?,
                    timestamp: order.timestamp,
                };
                executed = Some((
                    Order {
                        quantity: update.filled_qty,
                        price,
                        ..order.clone()
                    },
                    fill,
                ));
            }
            analyst.handle_order_update(update);
        }
        if executed.is_none() {
            bail!("Simulator: no execution report for order {}", order.id);
        }
        Ok(executed)
    }

    pub async fn run_with_bars(
        &self,
        symbol: &str,
        bars: &[Candle],
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        spy_bars: Option<Vec<Candle>>,
    ) -> Result<BacktestResult> {
        self.run_with_multi_bars(&[symbol.to_string()], bars, start, end, spy_bars)
            .await
    }

    /// Run a backtest on chronologically ordered bars of one or more symbols. Buy and hold
    /// refers to the first symbol.
    pub async fn run_with_multi_bars(
        &self,
        symbols: &[String],
        bars: &[Candle],
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        spy_bars: Option<Vec<Candle>>,
    ) -> Result<BacktestResult> {
        let reference = symbols.first().context("Simulator: no symbols provided")?;
        if bars.is_empty() {
            bail!("Simulator: no bars provided for {}", symbols.join(", "));
        }

        let outcome = self.run_simulation(bars).await?;

        let benchmark_bars = match spy_bars {
            Some(bars) => bars,
            None => self
                .market_data
                .get_historical_bars("SPY", start, end, "1Day")
                .await
                .unwrap_or_default(),
        };
        let (alpha, beta, benchmark_correlation) =
            compare_to_benchmark(&outcome.daily_equity, &benchmark_bars);

        let mut closes = bars
            .iter()
            .filter(|bar| &bar.symbol == reference)
            .map(|bar| bar.close);
        let first_close = closes.next().unwrap_or(Decimal::ZERO);
        let last_close = closes.next_back().unwrap_or(first_close);

        Ok(BacktestResult {
            total_return_pct: change_pct(outcome.initial_equity, outcome.final_equity),
            buy_and_hold_return_pct: change_pct(first_close, last_close),
            trades: outcome.fills,
            closed_trades: outcome.closed_trades,
            total_fees: outcome.total_fees,
            initial_equity: outcome.initial_equity,
            final_equity: outcome.final_equity,
            max_drawdown_pct: outcome.max_drawdown_pct,
            daily_equity: outcome.daily_equity,
            periods_per_year: Stats::trading_days_per_year(reference),
            alpha,
            beta,
            benchmark_correlation,
        })
    }
}

/// Percentage change between two values, zero when the first one is not positive.
fn change_pct(from: Decimal, to: Decimal) -> Decimal {
    if from <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    (to - from) / from * dec!(100)
}
