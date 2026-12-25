use crate::application::agents::analyst::{Analyst, AnalystDependencies};
use crate::application::optimization::simulator::helpers::{
    BacktestClock, PointInTimeMarketData, bar_duration_ms, candle_timeframe, compare_to_benchmark,
};
use crate::application::optimization::simulator::{
    BacktestResult, InMemoryCandleRepository, Simulator, SourceAudit,
};
use crate::domain::market::point_in_time::{PointInTimeSeries, Stamped};
use crate::domain::market::source_divergence::SourceCheck;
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
use std::collections::{BTreeMap, HashMap};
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
    source_audit: Option<SourceAudit>,
}

impl Simulator {
    async fn build_analyst(
        &self,
        bars: &[Candle],
        clock: &BacktestClock,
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
                market_service: Arc::new(PointInTimeMarketData::new(
                    self.market_data.clone(),
                    clock.clone(),
                )),
                candle_repository: Some(Arc::new(InMemoryCandleRepository::new(
                    bars.to_vec(),
                    clock.clone(),
                ))),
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

    /// Run the bars of the execution venue one by one, in order:
    ///
    /// 1. at the open, the analyst receives every signal candle already known at that
    ///    moment, and nothing later;
    /// 2. its proposals, and the ones still waiting for a bar of their symbol, fill at
    ///    that open;
    /// 3. equity is marked at the close.
    ///
    /// Without `execution`, orders fill on the signal bars. With it, an entry is discarded
    /// when both sources disagree on the price of the candle that produced it. The last
    /// signal candle is never traded.
    async fn run_simulation(
        &self,
        signals: &[Candle],
        execution: Option<&[Candle]>,
    ) -> Result<SimulationOutcome> {
        let bars = execution.unwrap_or(signals);
        for feed in [signals, bars] {
            if feed.windows(2).any(|w| w[0].timestamp > w[1].timestamp) {
                bail!("Simulator: bars are not in chronological order");
            }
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
        let clock = BacktestClock::new(bar_duration_ms(
            signals,
            self.config.strategy.primary_timeframe,
        ));
        let mut analyst = self.build_analyst(signals, &clock, proposal_tx).await?;
        let signals = PointInTimeSeries::new(
            signals
                .iter()
                .map(|bar| Stamped {
                    event_time: bar.timestamp,
                    available_at: clock.available_at(bar),
                    source: "signal".to_string(),
                    value: bar.clone(),
                })
                .collect(),
        )?;
        let execution_closes: Option<HashMap<(&str, i64), Decimal>> = execution.map(|bars| {
            bars.iter()
                .map(|bar| ((bar.symbol.as_str(), bar.timestamp), bar.close))
                .collect()
        });
        let mut source_audit = execution.map(|_| SourceAudit::default());
        let mut last_seen = i64::MIN;
        let mut updates = self.execution_service.subscribe_order_updates().await?;

        let mut ledger = Ledger::new(initial_equity);
        let mut curve = EquityCurve::new(first.timestamp, initial_equity);
        let mut fills = Vec::new();
        let mut waiting: Vec<TradeProposal> = Vec::new();
        let mut closes: BTreeMap<String, Decimal> = BTreeMap::new();
        let mut final_equity = initial_equity;
        let mut halted = false;

        for group in bars.chunk_by(|a, b| a.timestamp == b.timestamp) {
            let now = group[0].timestamp;
            let known = if halted {
                &[]
            } else {
                signals.between(last_seen, now)
            };
            for signal in known {
                let candle = &signal.value;
                clock.advance_to(signal.available_at);
                analyst.process_candle(candle.clone()).await;

                let check = match &execution_closes {
                    Some(closes) => SourceCheck::compare(
                        candle.close,
                        closes
                            .get(&(candle.symbol.as_str(), candle.timestamp))
                            .copied(),
                    ),
                    None => SourceCheck::Agree,
                };
                if let Some(audit) = &mut source_audit {
                    audit.count(&check);
                }
                while let Ok(proposal) = proposal_rx.try_recv() {
                    if proposal.side == OrderSide::Buy && !check.allows_entry() {
                        warn!("Simulator: entry discarded, price sources disagree: {check:?}");
                        if let Some(audit) = &mut source_audit {
                            audit.discarded_entries += 1;
                        }
                        continue;
                    }
                    waiting.push(proposal);
                }
            }
            last_seen = now;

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
            curve.record(now, final_equity);
            if halted {
                continue;
            }
            let loss_pct = (initial_equity - final_equity) / initial_equity * dec!(100);
            if loss_pct > MAX_LOSS_PCT {
                info!("Simulator: CIRCUIT BREAKER, {loss_pct:.2}% lost. Halting trading.");
                halted = true;
                waiting.clear();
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
            source_audit,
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
        self.run_with_sources(symbols, bars, None, start, end, spy_bars)
            .await
    }

    /// Like [`Self::run_with_multi_bars`], with the signals computed on `signals` and the
    /// orders filled and valued on `execution`, when it is present.
    pub async fn run_with_sources(
        &self,
        symbols: &[String],
        signals: &[Candle],
        execution: Option<&[Candle]>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        spy_bars: Option<Vec<Candle>>,
    ) -> Result<BacktestResult> {
        let reference = symbols.first().context("Simulator: no symbols provided")?;
        let bars = execution.unwrap_or(signals);
        if bars.is_empty() || signals.is_empty() {
            bail!("Simulator: no bars provided for {}", symbols.join(", "));
        }

        let outcome = self.run_simulation(signals, execution).await?;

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
            source_audit: outcome.source_audit,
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
