//! Живая проба спота Bitget на API V3 (pulpo #27): стакан `books`, сделки
//! `publicTrade` и REST V3.
//!
//! 1. REST: `exchange_info` (число Trading USDT, статусы акций и живых пар
//!    с `areaSymbol = yes`), лимиты `trades` и `orderbook`, научная нотация
//!    в стакане BABYDOGEUSDT, порядок свечей.
//! 2. WS: подписывает символы из `SYMBOLS`, которые `exchange_info` считает
//!    торгуемыми (как коллектор), на книги и сделки. Раз в 60 с сверяет
//!    топ-20 книги, собранной из эмитов гейтвея, с REST `orderbook(sym, 20)`
//!    и печатает по символу число эмитов книги, сделок и повторов id сделок;
//!    общие счётчики — разрывы seq, ресинки, перекрытия (дельта накрыла seq
//!    книги), ошибки подписки, переподключения — по сообщениям гейтвея в
//!    tracing.
//!
//! Символы — env `SYMBOLS` (`BTCUSDT,ETHUSDT,…`), длительность —
//! `DURATION_SECS` (по умолчанию 900).
//!
//! Run: cargo run -p gateway-bitget --example spot_books_v3

use gateway_bitget::spot::mapper::bitget_symbol_to_unified;
use gateway_bitget::BitgetSpot;
use gateway_core::{Exchange, Interval, LocalOrderBook, OrderBook, Symbol, SymbolStatus};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_stream::StreamExt;
use tracing::field::{Field, Visit};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

const DEFAULT_SYMBOLS: &str = "BTCUSDT,ETHUSDT,SOLUSDT,PIUSDT,SOPHUSDT,PREOPAIUSDT,USDGOUSDT,\
     BABYDOGEUSDT,CUDISUSDT,RNVDAUSDT";

/// Пары, чей статус в `exchange_info` печатаем отдельно: акции (не Trading)
/// и живые пары с `areaSymbol = yes` (Trading).
const WATCH_STATUS: &[&str] = &[
    "RNVDAUSDT",
    "RSPYUSDT",
    "PIUSDT",
    "SOPHUSDT",
    "PREOPAIUSDT",
    "USDGOUSDT",
];

const TOP: usize = 20;

/// Счётчики по сообщениям гейтвея в tracing.
#[derive(Default)]
struct Counters {
    gaps: AtomicU64,
    resyncs: AtomicU64,
    overlaps: AtomicU64,
    ws_errors: AtomicU64,
    reconnects: AtomicU64,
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
        let counter = if fields.message.contains("sequence gap") {
            &self.0.gaps
        } else if fields.message.contains("local book initialized") && fields.was_resync {
            &self.0.resyncs
        } else if fields.message.contains("delta overlaps local book seq") {
            &self.0.overlaps
        } else if fields.message.contains("Bitget WS error event") {
            &self.0.ws_errors
        } else if fields.message.contains("Bitget WS reconnected") {
            &self.0.reconnects
        } else {
            return;
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// Книга символа из эмитов гейтвея и итоги сверок с REST.
#[derive(Default)]
struct SymbolStats {
    book: LocalOrderBook,
    book_msgs: u64,
    trades: u64,
    dup_trades: u64,
    trade_ids: HashSet<String>,
    checks: u64,
    best_matches: u64,
    top_matched: u64,
    top_total: u64,
}

/// Лучшие цены и топ книги на момент перед REST-запросом.
struct LocalTop {
    bids: Vec<Decimal>,
    asks: Vec<Decimal>,
}

fn pair(symbol: &Symbol) -> String {
    format!("{}{}", symbol.base, symbol.quote)
}

fn percent(part: u64, total: u64) -> u64 {
    if total == 0 {
        0
    } else {
        part * 100 / total
    }
}

/// Сколько цен REST-топа есть в топе локальной книги.
fn matched(local: &[Decimal], rest: &[Decimal]) -> u64 {
    rest.iter().filter(|p| local.contains(p)).count() as u64
}

async fn rest_checks(spot: &BitgetSpot) -> anyhow::Result<HashSet<Symbol>> {
    let info = spot.exchange_info().await?;
    let trading: HashSet<Symbol> = info
        .symbols
        .iter()
        .filter(|s| s.status == SymbolStatus::Trading)
        .map(|s| s.symbol.clone())
        .collect();
    let trading_usdt = trading.iter().filter(|s| s.quote == "USDT").count();
    println!(
        "exchange_info: {} symbols, Trading {}, Trading USDT {trading_usdt}",
        info.symbols.len(),
        trading.len()
    );
    for raw in WATCH_STATUS {
        let status = info
            .symbols
            .iter()
            .find(|s| s.raw_symbol == *raw)
            .map(|s| format!("{:?}", s.status))
            .unwrap_or_else(|| "absent".into());
        println!("  {raw:<12} {status}");
    }

    let btc = Symbol::new("BTC", "USDT");
    match spot.trades(&btc, 500).await {
        Ok(t) => println!("trades(BTCUSDT, 500): {} trades", t.len()),
        Err(e) => println!("trades(BTCUSDT, 500): ERROR {e}"),
    }
    match spot.orderbook(&btc, 5000).await {
        Ok(ob) => println!(
            "orderbook(BTCUSDT, 5000): bids {} asks {}",
            ob.bids.len(),
            ob.asks.len()
        ),
        Err(e) => println!("orderbook(BTCUSDT, 5000): ERROR {e}"),
    }
    match spot.orderbook(&Symbol::new("BABYDOGE", "USDT"), 50).await {
        Ok(ob) => println!(
            "orderbook(BABYDOGEUSDT, 50): bids {} asks {}, best {:?} / {:?}",
            ob.bids.len(),
            ob.asks.len(),
            ob.bids.first().map(|l| l.price),
            ob.asks.first().map(|l| l.price)
        ),
        Err(e) => println!("orderbook(BABYDOGEUSDT, 50): ERROR {e}"),
    }
    match spot.candles(&btc, Interval::M1, 5).await {
        Ok(c) => println!(
            "candles(BTCUSDT, 1m, 5): {} candles, ascending {}",
            c.len(),
            c.windows(2).all(|w| w[0].open_time_ms < w[1].open_time_ms)
        ),
        Err(e) => println!("candles(BTCUSDT, 1m, 5): ERROR {e}"),
    }
    Ok(trading)
}

/// Сверка топ-20 каждой книги с REST: локальный топ снимается перед
/// запросами, REST-запросы идут параллельно — разнос по времени ≈ RTT.
async fn compare(spot: &BitgetSpot, symbols: &[Symbol], stats: &mut BTreeMap<String, SymbolStats>) {
    let local: Vec<Option<LocalTop>> = symbols
        .iter()
        .map(|s| {
            stats
                .get(&pair(s))
                .filter(|st| st.book_msgs > 0)
                .map(|st| LocalTop {
                    bids: st.book.bids.keys().rev().take(TOP).copied().collect(),
                    asks: st.book.asks.keys().take(TOP).copied().collect(),
                })
        })
        .collect();
    let rest =
        futures::future::join_all(symbols.iter().map(|s| spot.orderbook(s, TOP as u16))).await;

    for ((symbol, local), rest) in symbols.iter().zip(local).zip(rest) {
        let key = pair(symbol);
        let Some(local) = local else {
            println!("  {key:<14} no book yet");
            continue;
        };
        let ob = match rest {
            Ok(ob) => ob,
            Err(e) => {
                println!("  {key:<14} REST ERROR {e}");
                continue;
            }
        };
        let rest_bids: Vec<Decimal> = ob.bids.iter().map(|l| l.price).collect();
        let rest_asks: Vec<Decimal> = ob.asks.iter().map(|l| l.price).collect();
        let best_ok =
            local.bids.first() == rest_bids.first() && local.asks.first() == rest_asks.first();
        let bid_m = matched(&local.bids, &rest_bids);
        let ask_m = matched(&local.asks, &rest_asks);
        let Some(st) = stats.get_mut(&key) else {
            continue;
        };
        st.checks += 1;
        st.best_matches += u64::from(best_ok);
        st.top_matched += bid_m + ask_m;
        st.top_total += (rest_bids.len() + rest_asks.len()) as u64;
        println!(
            "  {key:<14} bids {:>4} asks {:>4} msgs {:>7} trades {:>6} dup {}  best {}  top{TOP} bid {}% ask {}%",
            st.book.bids.len(),
            st.book.asks.len(),
            st.book_msgs,
            st.trades,
            st.dup_trades,
            if best_ok { "ok" } else { "DIFF" },
            percent(bid_m, rest_bids.len() as u64),
            percent(ask_m, rest_asks.len() as u64),
        );
    }
}

fn print_counters(started: Instant, counters: &Counters) {
    println!(
        "--- t={}s gaps {}, resyncs {}, overlaps {}, ws errors {}, reconnects {}",
        started.elapsed().as_secs(),
        counters.gaps.load(Ordering::Relaxed),
        counters.resyncs.load(Ordering::Relaxed),
        counters.overlaps.load(Ordering::Relaxed),
        counters.ws_errors.load(Ordering::Relaxed),
        counters.reconnects.load(Ordering::Relaxed),
    );
}

fn apply_book(stats: &mut BTreeMap<String, SymbolStats>, ob: OrderBook) {
    let st = stats.entry(pair(&ob.symbol)).or_default();
    st.book.apply_diff(
        ob.bids.iter().map(|l| (l.price, l.qty)),
        ob.asks.iter().map(|l| (l.price, l.qty)),
        ob.sequence.unwrap_or(0),
    );
    st.book_msgs += 1;
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let counters = Arc::new(Counters::default());
    tracing_subscriber::registry()
        .with(LevelFilter::INFO)
        .with(tracing_subscriber::fmt::layer())
        .with(CountLayer(counters.clone()))
        .init();

    let requested: Vec<Symbol> = std::env::var("SYMBOLS")
        .unwrap_or_else(|_| DEFAULT_SYMBOLS.into())
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(bitget_symbol_to_unified)
        .collect();
    let duration = std::env::var("DURATION_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(900));

    let spot = BitgetSpot::public();
    let trading = rest_checks(&spot).await?;
    let (symbols, skipped): (Vec<Symbol>, Vec<Symbol>) =
        requested.into_iter().partition(|s| trading.contains(s));
    if !skipped.is_empty() {
        let names: Vec<String> = skipped.iter().map(pair).collect();
        println!("not Trading, not subscribed: {}", names.join(", "));
    }

    let mut books = spot.stream_orderbooks_batch(&symbols).await?;
    let mut trades = spot.stream_trades_batch(&symbols).await?;
    println!("Subscribed {} symbols for {duration:?}", symbols.len());

    let started = Instant::now();
    let mut stats: BTreeMap<String, SymbolStats> = BTreeMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    tick.tick().await;
    let deadline = tokio::time::sleep(duration);
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => break,
            _ = tick.tick() => {
                print_counters(started, &counters);
                compare(&spot, &symbols, &mut stats).await;
            }
            ob = books.next() => {
                let Some(ob) = ob else {
                    println!("book stream ended");
                    break;
                };
                apply_book(&mut stats, ob);
            }
            trade = trades.next() => {
                let Some(trade) = trade else {
                    println!("trade stream ended");
                    break;
                };
                let st = stats.entry(pair(&trade.symbol)).or_default();
                st.trades += 1;
                if let Some(id) = trade.trade_id {
                    if !st.trade_ids.insert(id) {
                        st.dup_trades += 1;
                    }
                }
            }
        }
    }

    print_counters(started, &counters);
    println!("=== summary (checks, best bid+ask match, top{TOP} price match)");
    for (key, st) in &stats {
        println!(
            "  {key:<14} checks {:>3}  best {:>3}%  top{TOP} {:>3}%  msgs {:>7} trades {:>6} dup {}",
            st.checks,
            percent(st.best_matches, st.checks),
            percent(st.top_matched, st.top_total),
            st.book_msgs,
            st.trades,
            st.dup_trades,
        );
    }
    let missing: Vec<String> = symbols
        .iter()
        .map(pair)
        .filter(|p| stats.get(p).map_or(true, |st| st.book_msgs == 0))
        .collect();
    if !missing.is_empty() {
        println!("  no book data: {}", missing.join(", "));
    }
    Ok(())
}
