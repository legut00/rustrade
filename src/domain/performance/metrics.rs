use super::stats::Stats;
use crate::domain::trading::types::Trade;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal_macros::dec;

const MS_PER_DAY: f64 = 86_400_000.0;

/// Comprehensive performance metrics for a trading strategy
///
/// Includes standard metrics like Sharpe ratio, win rate, and drawdowns.
/// Typically calculated from a series of trades over a backtest or live period.
#[derive(Debug, Clone, Default)]
pub struct PerformanceMetrics {
    // Returns
    pub total_return: Decimal,
    pub total_return_pct: Decimal,
    pub annualized_return_pct: Decimal,

    // Risk-Adjusted Returns
    pub sharpe_ratio: f64,
    pub sortino_ratio: f64,
    pub calmar_ratio: f64,
    pub omega_ratio: f64,

    // Benchmark-relative (when benchmark_returns provided)
    pub alpha: f64,
    pub beta: f64,

    // Drawdown
    pub max_drawdown: Decimal,
    pub max_drawdown_pct: Decimal,

    // Trade Statistics
    pub total_trades: usize,
    pub winning_trades: usize,
    pub losing_trades: usize,
    pub win_rate: f64,

    // Profit Metrics
    pub gross_profit: Decimal,
    pub gross_loss: Decimal,
    pub profit_factor: f64,
    pub average_win: Decimal,
    pub average_loss: Decimal,
    pub largest_win: Decimal,
    pub largest_loss: Decimal,

    // Consecutive Trades
    pub max_consecutive_wins: usize,
    pub max_consecutive_losses: usize,

    // Exposure
    pub total_days: f64,
    pub days_in_market: f64,
    pub exposure_pct: Decimal,
}

impl PerformanceMetrics {
    /// Calculate trade statistics when no equity curve is available: ratios that need daily
    /// returns stay at zero.
    ///
    /// # Arguments
    /// * `trades` - Completed trades with realized P&L
    /// * `initial_equity` - Starting capital
    pub fn calculate(
        trades: &[Trade],
        initial_equity: Decimal,
        _final_equity: Decimal,
        _period_days: f64,
    ) -> Self {
        let realized: Decimal = trades.iter().map(|t| t.pnl).sum();
        Self::from_parts(
            trades,
            initial_equity,
            initial_equity + realized,
            &[],
            0.0,
            252.0,
            None,
        )
    }

    /// Calculate performance metrics from a daily equity curve that includes the open
    /// positions.
    ///
    /// # Arguments
    /// * `trades` - Completed trades with realized P&L
    /// * `daily_equity` - (timestamp in milliseconds, equity), starting with the initial capital
    /// * `periods_per_year` - Observations per year (365 for crypto, 252 for stocks)
    /// * `benchmark_returns` - Daily returns of the benchmark, aligned with the curve
    pub fn calculate_from_equity_curve(
        trades: &[Trade],
        daily_equity: &[(i64, Decimal)],
        periods_per_year: f64,
        benchmark_returns: Option<&[Decimal]>,
    ) -> Self {
        let (Some(first), Some(last)) = (daily_equity.first(), daily_equity.last()) else {
            return Self::calculate(trades, Decimal::ZERO, Decimal::ZERO, 0.0);
        };
        let period_days = ((last.0 - first.0) as f64 / MS_PER_DAY).max(0.0);
        let equity: Vec<Decimal> = daily_equity.iter().map(|(_, e)| *e).collect();
        Self::from_parts(
            trades,
            first.1,
            last.1,
            &equity,
            period_days,
            periods_per_year,
            benchmark_returns,
        )
    }

    fn from_parts(
        trades: &[Trade],
        initial_equity: Decimal,
        final_equity: Decimal,
        equity_values: &[Decimal],
        period_days: f64,
        periods_per_year: f64,
        benchmark_returns: Option<&[Decimal]>,
    ) -> Self {
        let total_return = final_equity - initial_equity;
        let total_return_pct = if initial_equity > Decimal::ZERO {
            (total_return / initial_equity) * dec!(100)
        } else {
            Decimal::ZERO
        };

        // Annualized return using CAGR (Compound Annual Growth Rate)
        let annualized_return_pct = if period_days > 0.0 && initial_equity > Decimal::ZERO {
            let total_return_frac =
                total_return.to_f64().unwrap_or(0.0) / initial_equity.to_f64().unwrap_or(1.0);
            let years = period_days / 365.0;
            if years > 0.0 && total_return_frac > -1.0 {
                let ann_f64 = ((1.0 + total_return_frac).powf(1.0 / years) - 1.0) * 100.0;
                Decimal::from_f64_retain(ann_f64).unwrap_or(Decimal::ZERO)
            } else {
                Decimal::ZERO
            }
        } else {
            Decimal::ZERO
        };

        // Standard Stats
        let winning_trades: Vec<&Trade> = trades.iter().filter(|t| t.pnl > Decimal::ZERO).collect();
        let losing_trades: Vec<&Trade> = trades.iter().filter(|t| t.pnl < Decimal::ZERO).collect();
        let total_trades = trades.len();
        let num_wins = winning_trades.len();
        let num_losses = losing_trades.len();

        let win_rate = if total_trades > 0 {
            (num_wins as f64 / total_trades as f64) * 100.0
        } else {
            0.0
        };

        let gross_profit: Decimal = winning_trades.iter().map(|t| t.pnl).sum();
        let gross_loss: Decimal = losing_trades.iter().map(|t| t.pnl).sum();

        let profit_factor = if gross_loss < Decimal::ZERO {
            gross_profit.to_f64().unwrap_or(0.0) / gross_loss.abs().to_f64().unwrap_or(1.0)
        } else if gross_profit > Decimal::ZERO {
            f64::INFINITY
        } else {
            0.0
        };

        let average_win = if num_wins > 0 {
            gross_profit / Decimal::from(num_wins)
        } else {
            Decimal::ZERO
        };
        let average_loss = if num_losses > 0 {
            gross_loss / Decimal::from(num_losses)
        } else {
            Decimal::ZERO
        };
        let largest_win = winning_trades
            .iter()
            .map(|t| t.pnl)
            .max()
            .unwrap_or(Decimal::ZERO);
        let largest_loss = losing_trades
            .iter()
            .map(|t| t.pnl)
            .min()
            .unwrap_or(Decimal::ZERO);
        let (max_consecutive_wins, max_consecutive_losses) =
            Self::calculate_consecutive_streaks(trades);

        // Time Series Metrics (Sharpe, Drawdown)
        let max_drawdown_pct = Self::calculate_max_drawdown(equity_values);
        let max_drawdown = (max_drawdown_pct / dec!(100)) * initial_equity;

        let returns = Stats::calculate_returns(equity_values);
        let sharpe_ratio = Stats::sharpe_ratio(&returns, Some(periods_per_year));
        let sortino_ratio = Self::calculate_sortino_ratio(&returns, periods_per_year);
        let omega_ratio = Self::calculate_omega_ratio(&returns, Decimal::ZERO);

        let mdp_f64 = max_drawdown_pct.to_f64().unwrap_or(0.0);
        let calmar_ratio = if mdp_f64.abs() > 0.01 {
            annualized_return_pct.to_f64().unwrap_or(0.0) / mdp_f64.abs()
        } else {
            0.0
        };

        let days_in_market = Self::calculate_days_in_market(trades);
        let exposure_pct = if period_days > 0.0 {
            Decimal::from_f64_retain((days_in_market / period_days) * 100.0)
                .unwrap_or(Decimal::ZERO)
        } else {
            Decimal::ZERO
        };

        let (alpha, beta) = if let Some(benchmark_rets) = benchmark_returns {
            let (_a, b, _) = Stats::alpha_beta(&returns, benchmark_rets);
            let sum_returns: Decimal = benchmark_rets.iter().sum();
            let n_b_returns = Decimal::from(benchmark_rets.len().max(1));
            let periods = Decimal::from_f64_retain(periods_per_year).unwrap_or(Decimal::ZERO);
            let benchmark_annual = sum_returns / n_b_returns * periods * Decimal::from(100);

            let alpha_ann = annualized_return_pct - (b * benchmark_annual);
            let alpha_f64 = alpha_ann.to_f64().unwrap_or(0.0);
            let beta_f64 = b.to_f64().unwrap_or(0.0);
            (alpha_f64, beta_f64)
        } else {
            (0.0, 0.0)
        };

        Self {
            total_return,
            total_return_pct,
            annualized_return_pct,
            sharpe_ratio: sharpe_ratio.to_f64().unwrap_or(0.0),
            sortino_ratio,
            calmar_ratio,
            omega_ratio,
            alpha,
            beta,
            max_drawdown,
            max_drawdown_pct,
            total_trades,
            winning_trades: num_wins,
            losing_trades: num_losses,
            win_rate,
            gross_profit,
            gross_loss,
            profit_factor,
            average_win,
            average_loss,
            largest_win,
            largest_loss,
            max_consecutive_wins,
            max_consecutive_losses,
            total_days: period_days,
            days_in_market,
            exposure_pct,
        }
    }

    fn calculate_max_drawdown(equity_curve: &[Decimal]) -> Decimal {
        let mut max_dd = Decimal::ZERO;
        let mut peak = Decimal::ZERO;

        for &equity in equity_curve {
            if equity > peak {
                peak = equity;
            }

            if peak > Decimal::ZERO {
                let drawdown_pct = ((equity - peak) / peak) * dec!(100);
                // Cap at -100% (equity can't lose more than 100% of capital)
                let drawdown_pct = drawdown_pct.max(dec!(-100));
                if drawdown_pct < max_dd {
                    max_dd = drawdown_pct;
                }
            }
        }

        max_dd
    }

    fn calculate_sortino_ratio(returns: &[Decimal], periods_per_year: f64) -> f64 {
        if returns.is_empty() {
            return 0.0;
        }

        let sum_returns: Decimal = returns.iter().sum();
        let mean_return = sum_returns.to_f64().unwrap_or(0.0) / returns.len() as f64;

        // Only consider downside deviation (negative returns)
        let downside_returns: Vec<f64> = returns
            .iter()
            .filter(|&&r| r < Decimal::ZERO)
            .map(|r| r.to_f64().unwrap_or(0.0))
            .collect();

        if downside_returns.is_empty() {
            return if mean_return > 0.0 {
                f64::INFINITY
            } else {
                0.0
            };
        }

        // Standard Sortino: divide by total N, not just negative N
        let downside_variance =
            downside_returns.iter().map(|r| r.powi(2)).sum::<f64>() / returns.len() as f64;

        let downside_dev = downside_variance.sqrt();

        if downside_dev > 0.0 {
            mean_return * periods_per_year.sqrt() / downside_dev
        } else {
            0.0
        }
    }

    fn calculate_omega_ratio(returns: &[Decimal], threshold: Decimal) -> f64 {
        if returns.is_empty() {
            return 0.0;
        }

        let mut positive_sum = Decimal::ZERO;
        let mut negative_sum = Decimal::ZERO;

        for &r in returns {
            let diff = r - threshold;
            if diff > Decimal::ZERO {
                positive_sum += diff;
            } else if diff < Decimal::ZERO {
                negative_sum += diff.abs();
            }
        }

        if negative_sum == Decimal::ZERO {
            if positive_sum > Decimal::ZERO {
                return f64::INFINITY;
            } else {
                return 0.0;
            }
        }

        (positive_sum / negative_sum).to_f64().unwrap_or(0.0)
    }

    fn calculate_consecutive_streaks(trades: &[Trade]) -> (usize, usize) {
        let mut max_wins = 0;
        let mut max_losses = 0;
        let mut current_wins = 0;
        let mut current_losses = 0;

        for trade in trades {
            if trade.pnl > Decimal::ZERO {
                current_wins += 1;
                current_losses = 0;
                max_wins = max_wins.max(current_wins);
            } else if trade.pnl < Decimal::ZERO {
                current_losses += 1;
                current_wins = 0;
                max_losses = max_losses.max(current_losses);
            }
        }

        (max_wins, max_losses)
    }

    fn calculate_days_in_market(trades: &[Trade]) -> f64 {
        let mut total_seconds = 0i64;

        for trade in trades {
            if let Some(exit_ts) = trade.exit_timestamp {
                let duration = exit_ts - trade.entry_timestamp;
                // Trade timestamps are in milliseconds, convert to seconds
                total_seconds += duration / 1000;
            }
        }

        // Convert seconds to days
        (total_seconds as f64) / (60.0 * 60.0 * 24.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::trading::types::OrderSide;
    use rust_decimal_macros::dec;

    #[test]
    fn test_metrics_with_winning_trades() {
        let trades = vec![
            Trade {
                id: "1".to_string(),
                symbol: "AAPL".to_string(),
                side: OrderSide::Buy,
                entry_price: dec!(100),
                exit_price: Some(dec!(110)),
                quantity: dec!(10),
                pnl: dec!(100),
                entry_timestamp: 0,
                exit_timestamp: Some(86400000), // 1 day
                strategy_used: None,
                regime_detected: None,
                entry_reason: None,
                exit_reason: None,
                slippage: None,
                fees: dec!(0),
            },
            Trade {
                id: "2".to_string(),
                symbol: "AAPL".to_string(),
                side: OrderSide::Buy,
                entry_price: dec!(110),
                exit_price: Some(dec!(120)),
                quantity: dec!(10),
                pnl: dec!(100),
                entry_timestamp: 86400000,
                exit_timestamp: Some(172800000), // 2 days total
                strategy_used: None,
                regime_detected: None,
                entry_reason: None,
                exit_reason: None,
                slippage: None,
                fees: dec!(0),
            },
        ];

        let day = 86_400_000;
        let daily_equity = [(0, dec!(10000)), (day, dec!(10100)), (2 * day, dec!(10200))];

        let metrics =
            PerformanceMetrics::calculate_from_equity_curve(&trades, &daily_equity, 365.0, None);

        assert_eq!(metrics.total_return_pct, dec!(2));
        assert_eq!(metrics.total_days, 2.0);
        assert_eq!(metrics.exposure_pct, dec!(100));
        assert_eq!(metrics.total_trades, 2);
        assert_eq!(metrics.winning_trades, 2);
        assert_eq!(metrics.losing_trades, 0);
        assert_eq!(metrics.win_rate, 100.0);
        assert_eq!(metrics.gross_profit, dec!(200));
        assert_eq!(metrics.average_win, dec!(100));
        assert!(metrics.sharpe_ratio > 0.0);
    }

    #[test]
    fn test_metrics_with_mixed_trades() {
        let none = None::<String>;
        let none_dec = None::<Decimal>;
        let trades = vec![
            Trade {
                id: "1".to_string(),
                symbol: "AAPL".to_string(),
                side: OrderSide::Buy,
                entry_price: dec!(100),
                exit_price: Some(dec!(110)),
                quantity: dec!(10),
                pnl: dec!(100),
                entry_timestamp: 0,
                exit_timestamp: Some(86400000),
                strategy_used: none.clone(),
                regime_detected: none.clone(),
                entry_reason: none.clone(),
                exit_reason: none.clone(),
                slippage: none_dec,
                fees: dec!(0),
            },
            Trade {
                id: "2".to_string(),
                symbol: "AAPL".to_string(),
                side: OrderSide::Buy,
                entry_price: dec!(110),
                exit_price: Some(dec!(90)),
                quantity: dec!(10),
                pnl: dec!(-200),
                entry_timestamp: 86400000,
                exit_timestamp: Some(172800000),
                strategy_used: none.clone(),
                regime_detected: none.clone(),
                entry_reason: none.clone(),
                exit_reason: none.clone(),
                slippage: none_dec,
                fees: dec!(0),
            },
            Trade {
                id: "3".to_string(),
                symbol: "AAPL".to_string(),
                side: OrderSide::Buy,
                entry_price: dec!(90),
                exit_price: Some(dec!(105)),
                quantity: dec!(10),
                pnl: dec!(150),
                entry_timestamp: 172800000,
                exit_timestamp: Some(259200000),
                strategy_used: none.clone(),
                regime_detected: none.clone(),
                entry_reason: none.clone(),
                exit_reason: none.clone(),
                slippage: none_dec,
                fees: dec!(0),
            },
        ];

        let metrics = PerformanceMetrics::calculate(&trades, dec!(10000), dec!(10050), 365.0);

        assert_eq!(metrics.total_trades, 3);
        assert_eq!(metrics.winning_trades, 2);
        assert_eq!(metrics.losing_trades, 1);
        assert!((metrics.win_rate - 66.67).abs() < 0.1);
        assert_eq!(metrics.gross_profit, dec!(250));
        assert_eq!(metrics.gross_loss, dec!(-200));
        assert!((metrics.profit_factor - 1.25).abs() < 0.01);
    }

    #[test]
    fn test_time_series_metrics() {
        let trades = vec![Trade {
            id: "1".to_string(),
            symbol: "AAPL".to_string(),
            side: OrderSide::Buy,
            entry_price: dec!(100),
            exit_price: Some(dec!(110)),
            quantity: dec!(10),
            pnl: dec!(100),
            entry_timestamp: 1000,
            exit_timestamp: Some(2000),
            strategy_used: None,
            regime_detected: None,
            entry_reason: None,
            exit_reason: None,
            slippage: None,
            fees: dec!(0),
        }];

        let day = 86_400_000;
        let daily_equity = [
            (0, dec!(1000)),
            (day, dec!(1050)),
            (2 * day, dec!(1100)),
            (3 * day, dec!(1100)),
        ];

        let metrics =
            PerformanceMetrics::calculate_from_equity_curve(&trades, &daily_equity, 365.0, None);

        assert_eq!(metrics.max_drawdown, Decimal::ZERO);
    }

    #[test]
    fn test_advanced_ratios() {
        let returns = vec![dec!(0.05), dec!(-0.02), dec!(0.03), dec!(-0.01), dec!(0.04)];

        // Omega ratio with 0 threshold: sum(pos) / sum(abs(neg))
        // pos: 0.05 + 0.03 + 0.04 = 0.12
        // neg: |-0.02| + |-0.01| = 0.03
        // omega: 0.12 / 0.03 = 4.0

        let omega = PerformanceMetrics::calculate_omega_ratio(&returns, Decimal::ZERO);
        assert!((omega - 4.0).abs() < 1e-6);

        // Test calmar ratio logic through calculate_from_equity_curve
        // Create an equity curve with a known drawdown and return
        // Start: 1000
        // Day 1: 1500 (+50%)
        // Day 2: 750 (50% drawdown from peak 1500)
        // Day 3: 2000 (End equity, return = 100%, 3 days period)

        let trades = vec![Trade {
            id: "1".to_string(),
            symbol: "AAPL".to_string(),
            side: OrderSide::Buy,
            entry_price: dec!(100),
            exit_price: Some(dec!(200)),
            quantity: dec!(10),
            pnl: dec!(1000), // 100% gain on 1000 equity
            entry_timestamp: 1_000_000,
            exit_timestamp: Some(30_000_000_000),
            strategy_used: None,
            regime_detected: None,
            entry_reason: None,
            exit_reason: None,
            slippage: None,
            fees: dec!(0),
        }];

        let day = 100 * 86_400_000_i64; // sparse marks keep the annualized return finite
        let daily_equity = [
            (0, dec!(1000)),
            (day, dec!(1500)),
            (2 * day, dec!(750)), // -50% from the 1500 peak
            (3 * day, dec!(2000)),
        ];

        let metrics =
            PerformanceMetrics::calculate_from_equity_curve(&trades, &daily_equity, 365.0, None);

        assert_eq!(metrics.max_drawdown_pct, dec!(-50.0));
        assert!(metrics.calmar_ratio > 0.0); // Should be very high positive number
    }
}
