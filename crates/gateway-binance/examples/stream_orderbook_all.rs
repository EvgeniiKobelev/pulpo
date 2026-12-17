//! Живая проба бутстрапа книг Binance на всю вселенную USDT (#28).
//!
//! Берёт торгуемые USDT-символы из `exchange_info` (Futures — все перпы,
//! включая TradFi, как коллектор реплея), режет их на батчи по 100 и на
//! каждый батч вызывает `stream_orderbooks_batch` — одно WS-соединение
//! гейтвея на батч, как у коллектора. Печатает момент первой книги каждого
//! символа (первый `OrderBook` символа — готовая книга) и раз в 10 с сводку:
//! готово N из всех и сколько готово из top-100 по 24h-обороту. Время — от
//! начала подписки.
//!
//! Аргументы: рынок `spot|futures` и глубина REST-снимка `1000|500` (по
//! умолчанию 1000). Длительность — env `DURATION_SECS` (по умолчанию 900).
//! Строки гейтвея `local book initialized … was_resync=true` (INFO) — ресинки
//! после обрыва.
//!
//! Run: cargo run -p gateway-binance --example stream_orderbook_all -- futures 500

use gateway_binance::futures::ContractFilter;
use gateway_binance::{BinanceFutures, BinanceSpot, SnapshotDepth};
use gateway_core::{Exchange, Symbol, SymbolStatus, Ticker};
use std::cmp::Reverse;
use std::collections::HashSet;
use std::time::Duration;
use tokio::time::Instant;
use tokio_stream::StreamExt;

/// Символов на вызов `stream_orderbooks_batch` — как у коллектора: ровно
/// одно WS-соединение гейтвея (`MAX_STREAMS_PER_CONNECTION`).
const BATCH: usize = 100;
/// Сколько самых ликвидных символов отслеживать отдельно.
const TOP: usize = 100;

const USAGE: &str = "usage: stream_orderbook_all spot|futures [1000|500]";

fn report(start: Instant, ready: &HashSet<Symbol>, total: usize, top: &HashSet<Symbol>) {
    let top_ready = top.iter().filter(|s| ready.contains(*s)).count();
    println!(
        "--- {:>6.1}s  ready {}/{}  top-{} ready {}/{}",
        start.elapsed().as_secs_f64(),
        ready.len(),
        total,
        top.len(),
        top_ready,
        top.len()
    );
    let lagging: Vec<String> = top
        .iter()
        .filter(|s| !ready.contains(*s))
        .map(|s| format!("{}{}", s.base, s.quote))
        .collect();
    // Хвост top-100 по именам — когда его осталось немного.
    if (1..=10).contains(&lagging.len()) {
        println!("    top not ready: {}", lagging.join(", "));
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let mut args = std::env::args().skip(1);
    let market = args.next().unwrap_or_default();
    let depth = match args.next().as_deref() {
        None | Some("1000") => SnapshotDepth::L1000,
        Some("500") => SnapshotDepth::L500,
        Some(_) => anyhow::bail!(USAGE),
    };
    let exchange: Box<dyn Exchange> = match market.as_str() {
        "spot" => Box::new(BinanceSpot::public().with_snapshot_depth(depth)),
        "futures" => Box::new(
            BinanceFutures::public()
                .with_contract_filter(ContractFilter::AllPerpetuals)
                .with_snapshot_depth(depth),
        ),
        _ => anyhow::bail!(USAGE),
    };
    let duration = std::env::var("DURATION_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(900));

    let symbols: Vec<Symbol> = exchange
        .exchange_info()
        .await?
        .symbols
        .into_iter()
        .filter(|s| s.status == SymbolStatus::Trading && s.symbol.quote == "USDT")
        .map(|s| s.symbol)
        .collect();
    let universe: HashSet<&Symbol> = symbols.iter().collect();
    let mut tickers: Vec<Ticker> = exchange
        .all_tickers()
        .await?
        .into_iter()
        .filter(|t| universe.contains(&t.symbol))
        .collect();
    // Оборот в quote: volume_24h у Binance — базовый объём.
    tickers.sort_by_cached_key(|t| Reverse(t.volume_24h.saturating_mul(t.last_price)));
    let top: HashSet<Symbol> = tickers.into_iter().take(TOP).map(|t| t.symbol).collect();
    println!(
        "{market}, snapshot {depth:?}: {} USDT symbols, {} batches, top-{} by 24h turnover, for {duration:?}",
        symbols.len(),
        symbols.chunks(BATCH).len(),
        top.len()
    );

    let start = Instant::now();
    let mut books = futures::stream::SelectAll::new();
    for batch in symbols.chunks(BATCH) {
        books.push(exchange.stream_orderbooks_batch(batch).await?);
    }
    println!(
        "{:>7.1}s  subscribed {} batches",
        start.elapsed().as_secs_f64(),
        symbols.chunks(BATCH).len()
    );

    let mut ready: HashSet<Symbol> = HashSet::new();
    let mut top_ready = 0;
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    tick.tick().await;
    let deadline = tokio::time::sleep(duration);
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => break,
            _ = tick.tick() => report(start, &ready, symbols.len(), &top),
            ob = books.next() => {
                let Some(ob) = ob else {
                    println!("stream ended");
                    break;
                };
                if !ready.insert(ob.symbol.clone()) {
                    continue;
                }
                let at = start.elapsed().as_secs_f64();
                let in_top = top.contains(&ob.symbol);
                if in_top {
                    top_ready += 1;
                }
                println!(
                    "{at:>7.1}s  ready {}{}{}  ({}/{})",
                    ob.symbol.base,
                    ob.symbol.quote,
                    if in_top { "  top" } else { "" },
                    ready.len(),
                    symbols.len()
                );
                if in_top && top_ready == top.len() {
                    println!("{at:>7.1}s  === top-{} all ready", top.len());
                }
                if ready.len() == symbols.len() {
                    println!("{at:>7.1}s  === all {} ready", symbols.len());
                }
            }
        }
    }
    report(start, &ready, symbols.len(), &top);
    Ok(())
}
