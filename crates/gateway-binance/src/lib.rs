pub mod spot;
pub mod futures;
pub(crate) mod rate_limit;
pub(crate) mod liquidity;

pub use spot::BinanceSpot;
pub use futures::BinanceFutures;

/// Backwards-compatible alias.
pub type Binance = BinanceSpot;
