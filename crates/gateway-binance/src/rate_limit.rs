//! Глобальный token-bucket rate limiter для REST-вызовов.
//!
//! Binance считает rate limit "weight per minute" per IP. У Spot и Futures
//! разные лимиты (Spot: 6000/min, Futures: 2400/min) и разные хосты
//! (api.binance.com vs fapi.binance.com), поэтому их лимитеры независимы.
//!
//! Целевые скорости:
//! * Spot: 50 weight/sec (3000/min — 50% из 6000)
//! * Futures: 30 weight/sec (1800/min — 75% из 2400)
//!
//! Используется в первую очередь для REST snapshot orderbook'а; вес снимка
//! зависит от рынка и глубины — [`SnapshotDepth`].
//!
//! Ждущие обслуживаются по рангу: меньший ранг — раньше, при равном — в
//! порядке прихода. Без очереди сотни ждущих бутстрапа просыпались стадом, и
//! вес доставался тому, кто первым взял lock, — порядок был случайным.

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::trace;

/// Token bucket с непрерывным refill'ом и очередью ждущих по рангу.
pub struct WeightLimiter {
    /// Скорость пополнения токенов (единиц weight в секунду).
    rate_per_sec: f64,
    /// Максимальное число токенов (= burst capacity).
    capacity: f64,
    /// Под lock'ом нет `.await` — хватает синхронного mutex'а.
    state: Mutex<BucketState>,
    /// Будит ждущих, когда голова очереди могла смениться.
    queue_changed: Notify,
}

struct BucketState {
    tokens: f64,
    last_refill: Instant,
    /// Очередь ждущих `(rank, seq)`: вес получает наименьший ключ.
    waiting: BTreeSet<(u32, u64)>,
    next_seq: u64,
}

impl BucketState {
    fn refill(&mut self, rate_per_sec: f64, capacity: f64) {
        let now = Instant::now();
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate_per_sec).min(capacity);
        self.last_refill = now;
    }
}

impl WeightLimiter {
    pub fn new(rate_per_sec: f64, capacity: f64) -> Self {
        Self {
            rate_per_sec,
            capacity,
            state: Mutex::new(BucketState {
                tokens: capacity,
                last_refill: Instant::now(),
                waiting: BTreeSet::new(),
                next_seq: 0,
            }),
            queue_changed: Notify::new(),
        }
    }

    /// Встаёт в очередь с рангом `rank` (меньше — раньше, равные — в порядке
    /// прихода), дожидается своей очереди и `weight` токенов, потом списывает
    /// их. Если запрошенный weight больше capacity — списывает capacity:
    /// выше capacity bucket не наполняется, и ждать пришлось бы вечно.
    ///
    /// Брошенный future (шард вышел) освобождает своё место в очереди.
    pub async fn acquire(&self, weight: u32, rank: u32) {
        let want = f64::from(weight).min(self.capacity);
        let slot = self.enqueue(rank);
        loop {
            // Подписка до проверки под lock'ом: `notify_waiters` будит и ещё
            // не опрошенный `Notified`, поэтому смена головы между проверкой
            // и ожиданием не теряется.
            let queue_changed = self.queue_changed.notified();
            let deficit = {
                let mut state = self.lock();
                state.refill(self.rate_per_sec, self.capacity);
                if state.waiting.first() != Some(&slot.key) {
                    None
                } else if state.tokens >= want {
                    state.tokens -= want;
                    state.waiting.remove(&slot.key);
                    trace!(
                        weight,
                        rank,
                        remaining = state.tokens,
                        rate = self.rate_per_sec,
                        "weight acquired"
                    );
                    // `slot` на выходе будит остальных: голова сменилась.
                    return;
                } else {
                    Some(Duration::from_secs_f64(
                        (want - state.tokens) / self.rate_per_sec,
                    ))
                }
            };
            match deficit {
                // Голова очереди ждёт, пока накопится вес. Если за это время
                // встал ждущий с меньшим рангом, проснувшись, она уступит ему.
                Some(wait) => tokio::time::sleep(wait + Duration::from_millis(5)).await,
                None => queue_changed.await,
            }
        }
    }

    fn enqueue(&self, rank: u32) -> QueueSlot<'_> {
        let mut state = self.lock();
        let key = (rank, state.next_seq);
        state.next_seq += 1;
        state.waiting.insert(key);
        QueueSlot { limiter: self, key }
    }

    fn lock(&self) -> MutexGuard<'_, BucketState> {
        // Под lock'ом только арифметика и BTreeSet — паника там не случится,
        // а из-за отравления lock'а лимитер вставать не должен.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Место ждущего в очереди лимитера. Снимается при любом выходе из
/// `acquire`, в том числе когда future брошен: иначе голова очереди без
/// хозяина заблокировала бы всех остальных.
struct QueueSlot<'a> {
    limiter: &'a WeightLimiter,
    key: (u32, u64),
}

impl Drop for QueueSlot<'_> {
    fn drop(&mut self) {
        self.limiter.lock().waiting.remove(&self.key);
        self.limiter.queue_changed.notify_waiters();
    }
}

/// Глубина REST-снимка, с которого гейтвей собирает книгу
/// `stream_orderbooks_batch`. Вес снимка у Binance растёт с глубиной, а
/// бутстрап всей вселенной упирается в бюджет веса IP: снимок мельче — книги
/// готовы раньше. Уровни за краем снимка приходят только diff'ами: стоящая
/// заявка за краем не появится в книге, пока её не тронут.
///
/// По умолчанию [`SnapshotDepth::L1000`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SnapshotDepth {
    /// `limit=100`.
    L100,
    /// `limit=500`.
    L500,
    /// `limit=1000`.
    #[default]
    L1000,
}

impl SnapshotDepth {
    /// Значение `limit` запроса снимка.
    pub(crate) fn limit(self) -> u16 {
        match self {
            Self::L100 => 100,
            Self::L500 => 500,
            Self::L1000 => 1000,
        }
    }

    /// Вес `GET /api/v3/depth`: limit 1–100 → 5, 101–500 → 25, 501–1000 → 50.
    pub(crate) fn spot_weight(self) -> u32 {
        match self {
            Self::L100 => 5,
            Self::L500 => 25,
            Self::L1000 => 50,
        }
    }

    /// Вес `GET /fapi/v1/depth`: limit 100 → 5, 500 → 10, 1000 → 20.
    pub(crate) fn futures_weight(self) -> u32 {
        match self {
            Self::L100 => 5,
            Self::L500 => 10,
            Self::L1000 => 20,
        }
    }
}

/// Глобальные лимитеры. Создаются при первом обращении.
/// Spot: 50 weight/sec (50% от 6000/min), ёмкость — два снимка limit=1000.
/// Futures: 30 weight/sec (75% от 2400/min — Futures cheaper budget,
/// но 50% = 20/sec слишком медленно для initial bootstrap'а 600 символов).
pub fn spot_limiter() -> &'static WeightLimiter {
    static L: OnceLock<WeightLimiter> = OnceLock::new();
    L.get_or_init(|| WeightLimiter::new(50.0, 100.0))
}

pub fn futures_limiter() -> &'static WeightLimiter {
    static L: OnceLock<WeightLimiter> = OnceLock::new();
    L.get_or_init(|| WeightLimiter::new(30.0, 60.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn acquire_within_capacity_is_instant() {
        let l = WeightLimiter::new(10.0, 50.0);
        let start = Instant::now();
        l.acquire(20, 0).await;
        l.acquire(20, 0).await;
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(50),
            "elapsed: {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn acquire_above_capacity_throttles() {
        let l = WeightLimiter::new(20.0, 20.0);
        l.acquire(20, 0).await; // выпьем capacity
        let start = Instant::now();
        l.acquire(10, 0).await; // должен подождать ~500ms
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(400),
            "elapsed too fast: {:?}",
            elapsed
        );
    }

    /// Ждущий с меньшим рангом (ликвидный символ) получает вес раньше, хотя
    /// встал в очередь позже.
    #[tokio::test]
    async fn lower_rank_waiter_served_first() {
        let l = Arc::new(WeightLimiter::new(20.0, 20.0));
        l.acquire(20, 0).await; // выпьем capacity
        let (done_tx, mut done_rx) = mpsc::unbounded_channel();
        let spawn_waiter = |rank: u32| {
            let l = l.clone();
            let done_tx = done_tx.clone();
            tokio::spawn(async move {
                l.acquire(10, rank).await;
                let _ = done_tx.send(rank);
            })
        };
        spawn_waiter(10);
        tokio::time::sleep(Duration::from_millis(50)).await;
        spawn_waiter(1);

        let order = tokio::time::timeout(Duration::from_secs(5), async {
            (done_rx.recv().await, done_rx.recv().await)
        })
        .await
        .expect("ждущие не получили вес");
        assert_eq!(order, (Some(1), Some(10)));
    }

    /// Брошенный ждущий (шард вышел, future дропнут) не держит очередь:
    /// следующий за ним получает вес.
    #[tokio::test]
    async fn dropped_waiter_does_not_block_queue() {
        let l = Arc::new(WeightLimiter::new(20.0, 20.0));
        l.acquire(20, 0).await; // выпьем capacity
        let head = {
            let l = l.clone();
            tokio::spawn(async move { l.acquire(10, 0).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        let next = {
            let l = l.clone();
            tokio::spawn(async move { l.acquire(10, 5).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        head.abort();

        tokio::time::timeout(Duration::from_secs(2), next)
            .await
            .expect("брошенная голова очереди заблокировала следующего")
            .expect("ждущий упал");
    }

    /// Вес снимка — данные протокола (доки Binance, сверено 16.12.2026):
    /// тест ловит регрессию вроде спотового «20 вместо 50».
    #[test]
    fn snapshot_depth_weights_match_binance_docs() {
        // (глубина, limit, вес spot, вес futures)
        let table = [
            (SnapshotDepth::L100, 100, 5, 5),
            (SnapshotDepth::L500, 500, 25, 10),
            (SnapshotDepth::L1000, 1000, 50, 20),
        ];
        for (depth, limit, spot, futures) in table {
            assert_eq!(
                (depth.limit(), depth.spot_weight(), depth.futures_weight()),
                (limit, spot, futures),
                "{depth:?}"
            );
        }
        assert_eq!(SnapshotDepth::default(), SnapshotDepth::L1000);
    }
}
