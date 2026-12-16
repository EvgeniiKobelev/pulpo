//! Живая проба стакана Gate Spot через `spot.obu` (Order Book V2, 400 уровней).
//!
//! Подписывается батчем на 5–10 символов и раз в 10 с печатает по каждому
//! символу глубину книги, собранной из эмитов гейтвея (bids/asks), число
//! сообщений и лучшие цены, а также общее число разрывов `U/u` и ресинков
//! (повторных полных снимков) — по сообщениям гейтвея в tracing.
//!
//! Символы — env `SYMBOLS` (`BTC_USDT,ETH_USDT,…`), длительность —
//! `DURATION_SECS` (по умолчанию 600).
//!
//! Run: cargo run -p gateway-gate --example spot_obu_stream

use gateway_core::{Exchange, LocalOrderBook, Symbol};
use gateway_gate::spot::mapper::gate_pair_to_unified;
use gateway_gate::GateSpot;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio_stream::StreamExt;
use tracing::field::{Field, Visit};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

const DEFAULT_SYMBOLS: &str =
    "BTC_USDT,ETH_USDT,SOL_USDT,DOGE_USDT,WLD_USDT,CL3L_USDT,TQQQX_USDT,GITCOIN_USDT";

/// Разрыв — warn гейтвея «sequence gap», ресинк — info «local book
/// initialized» с `was_resync = true`.
#[derive(Default)]
struct Counters {
    gaps: AtomicU64,
    resyncs: AtomicU64,
}

struct CountLayer(Arc<Counters>);

#[derive(Default)]
struct EventFields {
    message: String,
    was_resync: bool,
}

impl Visit for EventFields {
    fn record_bool(&mut self, field: &Field, value: bool) {
        if field.name() == "was_resync" {
            self.was_resync = value;
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for CountLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = EventFields::default();
        event.record(&mut fields);
        if fields.message.contains("sequence gap") {
            self.0.gaps.fetch_add(1, Ordering::Relaxed);
        }
        if fields.message.contains("local book initialized") && fields.was_resync {
            self.0.resyncs.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct BookStats {
    book: LocalOrderBook,
    msgs: u64,
}

fn report(books: &BTreeMap<String, BookStats>, symbols: &[Symbol], counters: &Counters) {
    let total: u64 = books.values().map(|b| b.msgs).sum();
    println!(
        "--- msgs {total}, gaps {}, resyncs {}",
        counters.gaps.load(Ordering::Relaxed),
        counters.resyncs.load(Ordering::Relaxed)
    );
    for (pair, stats) in books {
        let best_bid = stats.book.bids.keys().next_back();
        let best_ask = stats.book.asks.keys().next();
        let crossed = matches!((best_bid, best_ask), (Some(b), Some(a)) if b >= a);
        println!(
            "  {pair:<14} bids {:>4} asks {:>4} msgs {:>6}  best {:?} / {:?}{}",
            stats.book.bids.len(),
            stats.book.asks.len(),
            stats.msgs,
            best_bid,
            best_ask,
            if crossed { "  CROSSED" } else { "" }
        );
    }
    let missing: Vec<String> = symbols
        .iter()
        .map(|s| format!("{}_{}", s.base, s.quote))
        .filter(|p| !books.contains_key(p))
        .collect();
    if !missing.is_empty() {
        println!("  no data: {}", missing.join(", "));
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let counters = Arc::new(Counters::default());
    tracing_subscriber::registry()
        .with(LevelFilter::INFO)
        .with(tracing_subscriber::fmt::layer())
        .with(CountLayer(counters.clone()))
        .init();

    let symbols: Vec<Symbol> = std::env::var("SYMBOLS")
        .unwrap_or_else(|_| DEFAULT_SYMBOLS.into())
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(gate_pair_to_unified)
        .collect();
    let duration = std::env::var("DURATION_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(600));

    let spot = GateSpot::public();
    let mut stream = spot.stream_orderbooks_batch(&symbols).await?;
    println!("Subscribed {} symbols for {duration:?}", symbols.len());

    let mut books: BTreeMap<String, BookStats> = BTreeMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    tick.tick().await;
    let deadline = tokio::time::sleep(duration);
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => break,
            _ = tick.tick() => report(&books, &symbols, &counters),
            ob = stream.next() => {
                let Some(ob) = ob else {
                    println!("stream ended");
                    break;
                };
                let pair = format!("{}_{}", ob.symbol.base, ob.symbol.quote);
                let stats = books.entry(pair).or_insert_with(|| BookStats {
                    book: LocalOrderBook::new(),
                    msgs: 0,
                });
                stats.book.apply_diff(
                    ob.bids.iter().map(|l| (l.price, l.qty)),
                    ob.asks.iter().map(|l| (l.price, l.qty)),
                    ob.sequence.unwrap_or(0),
                );
                stats.msgs += 1;
            }
        }
    }
    report(&books, &symbols, &counters);
    Ok(())
}
