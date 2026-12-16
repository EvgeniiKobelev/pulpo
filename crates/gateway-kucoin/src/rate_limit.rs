//! Глобальный token-bucket лимитер REST-снимков стакана KuCoin Spot — копия
//! `gateway-binance/src/rate_limit.rs` со своим бюджетом.
//!
//! Полный стакан `/api/v3/market/orderbook/level2` весит 3 в пуле Spot.
//! Квота пула по VIP-уровню не проверена, поэтому держим ~10 снимков в
//! секунду (30 веса/с): холодный старт 697 книг укладывается в ≈70 с.

use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::trace;

/// Token bucket с непрерывным refill'ом.
pub struct WeightLimiter {
    /// Скорость пополнения токенов (единиц weight в секунду).
    rate_per_sec: f64,
    /// Максимальное число токенов (= burst capacity).
    capacity: f64,
    state: Mutex<BucketState>,
}

struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

impl WeightLimiter {
    pub fn new(rate_per_sec: f64, capacity: f64) -> Self {
        Self {
            rate_per_sec,
            capacity,
            state: Mutex::new(BucketState {
                tokens: capacity,
                last_refill: Instant::now(),
            }),
        }
    }

    /// Дожидается, пока в bucket'е будет хотя бы `weight` токенов, потом
    /// списывает их.
    pub async fn acquire(&self, weight: u32) {
        let want = weight as f64;
        loop {
            let wait = {
                let mut state = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now
                    .saturating_duration_since(state.last_refill)
                    .as_secs_f64();
                state.tokens = (state.tokens + elapsed * self.rate_per_sec).min(self.capacity);
                state.last_refill = now;

                if state.tokens >= want {
                    state.tokens -= want;
                    trace!(
                        weight,
                        remaining = state.tokens,
                        rate = self.rate_per_sec,
                        "weight acquired"
                    );
                    return;
                }

                let deficit = want - state.tokens;
                Duration::from_secs_f64(deficit / self.rate_per_sec)
            };
            // Спим за пределами lock'а.
            tokio::time::sleep(wait + Duration::from_millis(5)).await;
        }
    }
}

/// Лимитер снимков Spot: 30 weight/sec (~10 снимков), burst 60.
pub fn spot_limiter() -> &'static WeightLimiter {
    static L: OnceLock<WeightLimiter> = OnceLock::new();
    L.get_or_init(|| WeightLimiter::new(30.0, 60.0))
}
