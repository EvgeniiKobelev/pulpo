//! Ранги ликвидности символов для очереди REST-снимков книг.
//!
//! Бутстрап всей вселенной упирается в вес снимков: сотни книг Futures
//! собираются минуты. Ранг по 24h-обороту ставит ликвидные символы в начало
//! очереди лимитера ([`WeightLimiter::acquire`]), и их книги готовы первыми:
//! на первые 100 символов приходится ~95% оборота.
//!
//! [`WeightLimiter::acquire`]: crate::rate_limit::WeightLimiter::acquire

use crate::futures::rest::BinanceFuturesRest;
use crate::rate_limit::{futures_limiter, spot_limiter};
use crate::spot::rest::BinanceRest;
use gateway_core::{Result, Symbol, Ticker};
use rust_decimal::Decimal;
use std::cmp::Reverse;
use std::collections::HashMap;
use tokio::sync::OnceCell;
use tracing::{info, warn};

/// Вес `GET /api/v3/ticker/24hr` без symbol.
const SPOT_TICKERS_WEIGHT: u32 = 80;
/// Вес `GET /fapi/v1/ticker/24hr` без symbol.
const FUTURES_TICKERS_WEIGHT: u32 = 40;

/// Ранг символа по 24h-обороту в quote: 0 — самый ликвидный.
#[derive(Debug, Default)]
pub(crate) struct LiquidityRanks(HashMap<Symbol, u32>);

impl LiquidityRanks {
    fn from_tickers(mut tickers: Vec<Ticker>) -> Self {
        tickers.sort_by_cached_key(|t| Reverse(turnover(t)));
        let mut ranks = HashMap::with_capacity(tickers.len());
        for (rank, ticker) in (0u32..).zip(tickers) {
            ranks.entry(ticker.symbol).or_insert(rank);
        }
        Self(ranks)
    }

    /// Ранг символа; неизвестный (листинг новее тикеров) — в хвост очереди.
    pub(crate) fn rank(&self, symbol: &Symbol) -> u32 {
        self.0.get(symbol).copied().unwrap_or(u32::MAX)
    }
}

/// Оборот в quote: `volume_24h` у Binance — базовый объём.
fn turnover(ticker: &Ticker) -> Decimal {
    ticker.volume_24h.saturating_mul(ticker.last_price)
}

/// Ранги Spot на процесс. Ранг нужен только для порядка очереди, суточная
/// свежесть ему не важна — тикеры запрашиваются один раз.
pub(crate) async fn spot_ranks(rest: &BinanceRest) -> &'static LiquidityRanks {
    static RANKS: OnceCell<LiquidityRanks> = OnceCell::const_new();
    RANKS
        .get_or_init(|| async {
            spot_limiter().acquire(SPOT_TICKERS_WEIGHT, 0).await;
            load(rest.all_tickers().await, "Spot")
        })
        .await
}

/// Ранги Futures на процесс — см. [`spot_ranks`].
pub(crate) async fn futures_ranks(rest: &BinanceFuturesRest) -> &'static LiquidityRanks {
    static RANKS: OnceCell<LiquidityRanks> = OnceCell::const_new();
    RANKS
        .get_or_init(|| async {
            futures_limiter().acquire(FUTURES_TICKERS_WEIGHT, 0).await;
            load(rest.all_tickers().await, "Futures")
        })
        .await
}

/// Тикеры не получены — пустая карта: все ранги `u32::MAX`, и очередь
/// лимитера идёт в порядке прихода, как без рангов.
fn load(tickers: Result<Vec<Ticker>>, market: &str) -> LiquidityRanks {
    match tickers {
        Ok(tickers) => {
            let ranks = LiquidityRanks::from_tickers(tickers);
            info!(
                symbols = ranks.0.len(),
                "Binance {market}: liquidity ranks loaded"
            );
            ranks
        }
        Err(e) => {
            warn!(
                error = %e,
                "Binance {market}: tickers for liquidity ranks failed, snapshots in arrival order"
            );
            LiquidityRanks::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_core::ExchangeId;
    use rust_decimal_macros::dec;

    fn ticker(base: &str, volume_24h: Decimal, last_price: Decimal) -> Ticker {
        Ticker {
            exchange: ExchangeId::BinanceFutures,
            symbol: Symbol::new(base, "USDT"),
            last_price,
            bid: None,
            ask: None,
            volume_24h,
            price_change_pct_24h: None,
            timestamp_ms: 0,
        }
    }

    /// Ранг — по обороту в quote (объём × цена), а не по базовому объёму: у
    /// дешёвых монет базовый объём огромный при скромном обороте.
    #[test]
    fn ranks_by_quote_turnover() {
        let ranks = LiquidityRanks::from_tickers(vec![
            ticker("PEPE", dec!(5000000000000), dec!(0.00001)), // 50M
            ticker("SOL", dec!(10000000), dec!(150)),           // 1.5B
            ticker("BTC", dec!(100000), dec!(90000)),           // 9B
        ]);
        let rank = |base: &str| ranks.rank(&Symbol::new(base, "USDT"));
        assert_eq!((rank("BTC"), rank("SOL"), rank("PEPE")), (0, 1, 2));
        assert_eq!(rank("NEWLISTING"), u32::MAX);
    }
}
