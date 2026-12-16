use crate::spot::mapper::*;
use crate::spot::rest::BybitRest;
use futures::{SinkExt, StreamExt};
use gateway_core::*;
use rust_decimal::Decimal;
use std::collections::{HashMap, VecDeque};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

const WS_URL: &str = "wss://stream.bybit.com/v5/public/spot";

/// Bybit Spot канал `orderbook.1000` шлёт 1000 уровней на snapshot и дельты
/// при изменениях. Эмитим всю поддерживаемую глубину.
const TOP_LEVELS: usize = 1000;

/// Сколько update'ов копим в буфер пока ждём REST snapshot на re-sync.
const MAX_BUFFER: usize = 1024;

/// Bybit Spot ограничивает 10 args на subscribe-фрейм, поэтому шлём их
/// чанками. На одно соединение можно вешать сколько угодно subscribe'ов
/// до общего лимита соединения.
const SUBSCRIBE_CHUNK: usize = 10;

// ---------------------------------------------------------------------------
// Core helper
// ---------------------------------------------------------------------------

/// Кадры с `topic` идут как `WsFrame::Data`; на каждом обрыве, перед
/// реконнектом, — одна отметка `WsFrame::Disconnected` (стримам без книг —
/// `ws_data`).
async fn subscribe_and_stream(
    topics: Vec<String>,
) -> Result<BoxStream<WsFrame<serde_json::Value>>> {
    let (ws_stream, _) =
        connect_timeout(connect_async(WS_URL))
            .await
            .map_err(|e| GatewayError::WebSocket {
                exchange: ExchangeId::BybitSpot,
                message: e.to_string(),
            })?;

    let (mut write, read) = ws_stream.split();

    for chunk in topics.chunks(SUBSCRIBE_CHUNK) {
        let sub = serde_json::json!({"op": "subscribe", "args": chunk});
        write
            .send(Message::text(sub.to_string()))
            .await
            .map_err(|e| GatewayError::WebSocket {
                exchange: ExchangeId::BybitSpot,
                message: e.to_string(),
            })?;
    }

    let (tx, rx) = mpsc::channel::<WsFrame<serde_json::Value>>(2048);

    tokio::spawn(async move {
        let mut write = write;
        let mut read = read;
        let mut backoff = Duration::from_secs(1);
        let mut idle = ReadIdle::new(WS_READ_IDLE_TIMEOUT);

        'outer: loop {
            // Bybit `orderbook.1000` отдаёт snapshot 1000 уровней, но дельты
            // приходят только для top-N (на практике меньше 1000). Дальние
            // уровни stale в pulpo'шной LocalOrderBook. Каждые 5 мин
            // ре-сабскрайбим — Bybit отвечает type="snapshot" с актуальной
            // книгой, pulpo через diff_against_prev обновляет stale.
            let mut resub_interval = tokio::time::interval(Duration::from_secs(300));
            resub_interval.tick().await;
            // Клиентский ping раз в 20 с (Bybit v5 его ждёт): тихое, но живое
            // соединение всё равно даёт кадр — ответ `ret_msg: pong`, и
            // дедлайн тишины не рвёт его зря.
            let mut ping_interval = tokio::time::interval(Duration::from_secs(20));
            ping_interval.tick().await;
            idle.touch();

            loop {
                // biased: тикеры раньше чтения — поток данных их не вытеснит;
                // дедлайн тишины последним — при готовом кадре он не выигрывает.
                tokio::select! {
                    biased;
                    // Потребитель бросил стрим — закрываем соединение сразу.
                    _ = tx.closed() => break 'outer,
                    _ = ping_interval.tick() => {
                        let ping = serde_json::json!({"op": "ping"});
                        if write.send(Message::text(ping.to_string())).await.is_err() {
                            break;
                        }
                    }
                    _ = resub_interval.tick() => {
                        debug!("Bybit spot WS: periodic resubscribe to refresh stale levels");
                        let mut all_ok = true;
                        for chunk in topics.chunks(SUBSCRIBE_CHUNK) {
                            let sub = serde_json::json!({"op":"subscribe","args":chunk});
                            if write.send(Message::text(sub.to_string())).await.is_err() {
                                all_ok = false;
                                break;
                            }
                        }
                        if !all_ok {
                            break;
                        }
                    }
                    msg_result = read.next() => {
                        idle.touch();
                        match msg_result {
                            Some(Ok(Message::Text(text))) => {
                                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                                    if json.get("op").and_then(|v| v.as_str()) == Some("ping") {
                                        // Ответ на наш ping тоже несёт op=ping:
                                        // {"success":true,"ret_msg":"pong",...}.
                                        if json.get("success").is_some() {
                                            continue;
                                        }
                                        let pong = serde_json::json!({"op": "pong"});
                                        let _ = write.send(Message::text(pong.to_string())).await;
                                        continue;
                                    }
                                    if matches!(
                                        json.get("op").and_then(|v| v.as_str()),
                                        Some("subscribe") | Some("pong")
                                    ) {
                                        continue;
                                    }
                                    if json.get("topic").is_some()
                                        && tx.send(WsFrame::Data(json)).await.is_err()
                                    {
                                        break 'outer;
                                    }
                                }
                            }
                            Some(Ok(Message::Ping(data))) => {
                                let _ = write.send(Message::Pong(data)).await;
                            }
                            Some(Ok(Message::Close(_))) => {
                                warn!("Bybit WS connection closed");
                                break;
                            }
                            Some(Err(e)) => {
                                warn!("Bybit WS error: {}", e);
                                break;
                            }
                            None => {
                                warn!("Bybit WS stream ended unexpectedly");
                                break;
                            }
                            _ => {}
                        }
                    }
                    _ = idle.expired() => {
                        warn!(
                            topics = topics.len(),
                            idle_secs = idle.timeout().as_secs(),
                            "Bybit Spot WS: no frames, connection presumed dead — reconnecting"
                        );
                        break;
                    }
                }
            }

            // Отметка обрыва — после всех принятых кадров: шард объявит свои
            // книги несшитыми до снимка переподписки.
            if tx.send(WsFrame::Disconnected).await.is_err() {
                break 'outer;
            }

            loop {
                if tx.is_closed() {
                    break 'outer;
                }
                warn!("Bybit WS reconnecting in {backoff:?}…");
                tokio::time::sleep(backoff).await;
                match connect_timeout(connect_async(WS_URL)).await {
                    Ok((ws, _)) => {
                        let (mut new_write, new_read) = ws.split();
                        let mut sub_ok = true;
                        for chunk in topics.chunks(SUBSCRIBE_CHUNK) {
                            let sub = serde_json::json!({"op": "subscribe", "args": chunk});
                            if new_write
                                .send(Message::text(sub.to_string()))
                                .await
                                .is_err()
                            {
                                sub_ok = false;
                                break;
                            }
                        }
                        if !sub_ok {
                            warn!("Bybit WS subscribe failed after reconnect");
                            backoff = (backoff * 2).min(Duration::from_secs(30));
                            continue;
                        }
                        write = new_write;
                        read = new_read;
                        backoff = Duration::from_secs(1);
                        info!("Bybit WS reconnected");
                        break;
                    }
                    Err(e) => {
                        warn!("Bybit WS reconnect failed: {}", e);
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                }
            }
        }
        debug!("Bybit WS stream ended");
    });

    Ok(Box::pin(ReceiverStream::new(rx)))
}

// ---------------------------------------------------------------------------
// Single-symbol streams
// ---------------------------------------------------------------------------

pub async fn stream_orderbook(
    config: &ExchangeConfig,
    symbol: &Symbol,
) -> Result<BoxStream<OrderBook>> {
    Ok(books_only(
        stream_orderbook_events_batch(config, std::slice::from_ref(symbol)).await?,
    ))
}

pub async fn stream_trades(
    _config: &ExchangeConfig,
    symbol: &Symbol,
) -> Result<BoxStream<Trade>> {
    let topic = format!("publicTrade.{}", unified_to_bybit(symbol));
    let raw_stream = ws_data(subscribe_and_stream(vec![topic]).await?);

    Ok(Box::pin(
        futures::stream::unfold(raw_stream, |mut stream| async move {
            loop {
                let json = stream.next().await?;
                let data = json.get("data")?;
                let trades: Vec<BybitWsTrade> = serde_json::from_value(data.clone()).ok()?;
                if !trades.is_empty() {
                    let converted: Vec<Trade> =
                        trades.into_iter().map(|t| t.into_trade()).collect();
                    return Some((futures::stream::iter(converted), stream));
                }
            }
        })
        .flatten(),
    ))
}

pub async fn stream_candles(
    _config: &ExchangeConfig,
    symbol: &Symbol,
    interval: Interval,
) -> Result<BoxStream<Candle>> {
    let topic = format!(
        "kline.{}.{}",
        interval_to_bybit(interval),
        unified_to_bybit(symbol)
    );
    let sym = symbol.clone();
    let raw_stream = ws_data(subscribe_and_stream(vec![topic]).await?);

    Ok(Box::pin(raw_stream.filter_map(move |json| {
        let sym = sym.clone();
        async move {
            let data = json.get("data")?;
            let klines: Vec<BybitWsKlineData> = serde_json::from_value(data.clone()).ok()?;
            let kline = klines.into_iter().next()?;
            Some(kline.into_candle(sym))
        }
    })))
}

// ---------------------------------------------------------------------------
// Batch streams
// ---------------------------------------------------------------------------

/// Стрим консистентного стакана (top-1000) для множества символов через канал
/// `orderbook.1000.{SYMBOL}`. Поддерживает локальный стакан per-symbol по
/// схеме Bybit:
///
/// 1. После subscribe канал шлёт `type="snapshot"` (полные 1000 уровней) → reset.
/// 2. Дальнейшие `type="delta"` валидируются: `u == local.last_u + 1`.
/// 3. `u==1` в delta → депth/уровень канала сбросился, reset как на snapshot.
/// 4. На gap (u > last_u + 1) → REST snapshot через `/v5/market/orderbook`
///    с буферизацией update'ов до его прихода.
/// 5. На initial sync эмитим top-1000.
/// 6. Каждый update эмитится как `OrderBook` с пришедшими уровнями.
/// 7. Обрыв соединения — `BookEvent::Stale` всех книг шарда, gap — `Stale`
///    символа. Следующий `Book` символа — книга снова сшита (снимок
///    переподписки или REST-ресинк).
pub async fn stream_orderbook_events_batch(
    config: &ExchangeConfig,
    symbols: &[Symbol],
) -> Result<BoxStream<BookEvent>> {
    let topics: Vec<String> = symbols
        .iter()
        .map(|s| format!("orderbook.1000.{}", unified_to_bybit(s)))
        .collect();
    let raw = subscribe_and_stream(topics).await?;

    let rest = Arc::new(BybitRest::new(config));
    let (out_tx, out_rx) = mpsc::channel::<BookEvent>(8192);

    tokio::spawn(maintain_shard(raw, out_tx, rest));

    Ok(Box::pin(ReceiverStream::new(out_rx)))
}

pub async fn stream_trades_batch(
    _config: &ExchangeConfig,
    symbols: &[Symbol],
) -> Result<BoxStream<Trade>> {
    let topics: Vec<String> = symbols
        .iter()
        .map(|s| format!("publicTrade.{}", unified_to_bybit(s)))
        .collect();
    let raw_stream = ws_data(subscribe_and_stream(topics).await?);

    Ok(Box::pin(
        futures::stream::unfold(raw_stream, |mut stream| async move {
            loop {
                let json = stream.next().await?;
                let data = json.get("data")?;
                let trades: Vec<BybitWsTrade> = serde_json::from_value(data.clone()).ok()?;
                if !trades.is_empty() {
                    let converted: Vec<Trade> =
                        trades.into_iter().map(|t| t.into_trade()).collect();
                    return Some((futures::stream::iter(converted), stream));
                }
            }
        })
        .flatten(),
    ))
}

// ---------------------------------------------------------------------------
// Maintain logic
// ---------------------------------------------------------------------------

struct BufferedDelta {
    u: u64,
    bids: Vec<(Decimal, Decimal)>,
    asks: Vec<(Decimal, Decimal)>,
    event_time: u64,
}

struct SymbolState {
    book: LocalOrderBook,
    last_u: u64,
    buffer: VecDeque<BufferedDelta>,
    bootstrap_in_flight: bool,
    resync_count: u32,
}

impl SymbolState {
    fn new() -> Self {
        Self {
            book: LocalOrderBook::with_max_per_side(TOP_LEVELS),
            last_u: 0,
            buffer: VecDeque::new(),
            bootstrap_in_flight: false,
            resync_count: 0,
        }
    }
}

struct SnapshotMsg {
    symbol: Symbol,
    last_u: u64,
    bids: Vec<(Decimal, Decimal)>,
    asks: Vec<(Decimal, Decimal)>,
}

async fn maintain_shard(
    mut raw: BoxStream<WsFrame<serde_json::Value>>,
    out_tx: mpsc::Sender<BookEvent>,
    rest: Arc<BybitRest>,
) {
    let mut states: HashMap<Symbol, SymbolState> = HashMap::new();
    let (snap_tx, mut snap_rx) = mpsc::channel::<SnapshotMsg>(256);

    loop {
        tokio::select! {
            biased;
            // Выход закрыт (потребитель бросил стрим или combined-подписка
            // не собралась) — шард выходит и дропает `raw`, сырой WS-таск
            // закрывает соединение; иначе шард жил бы вечно с реконнектами.
            _ = out_tx.closed() => {
                debug!("Bybit Spot maintain shard: consumer dropped");
                return;
            }

            ev = raw.next() => {
                let Some(frame) = ev else {
                    debug!("Bybit Spot maintain shard: ws stream ended");
                    return;
                };
                match frame {
                    WsFrame::Data(json) => {
                        if let Err(e) = handle_ws_event(&json, &mut states, &out_tx, &rest, &snap_tx).await {
                            debug!(error = %e, "bybit spot ws event ignored");
                        }
                    }
                    WsFrame::Disconnected => send_disconnected(&states, &out_tx).await,
                }
            }

            Some(snap) = snap_rx.recv() => {
                handle_snapshot(snap, &mut states, &out_tx).await;
            }
        }
    }
}

/// Соединение оборвалось: книги шарда с этого момента могут расходиться с
/// биржей. Состояние не трогаем — переподписка пришлёт `type=snapshot`, и
/// книга сбросится на него.
async fn send_disconnected(
    states: &HashMap<Symbol, SymbolState>,
    out_tx: &mpsc::Sender<BookEvent>,
) {
    if states.is_empty() {
        return;
    }
    let _ = out_tx
        .send(BookEvent::Stale {
            exchange: ExchangeId::BybitSpot,
            symbols: states.keys().cloned().collect(),
            reason: StaleReason::Disconnected,
        })
        .await;
}

async fn handle_ws_event(
    json: &serde_json::Value,
    states: &mut HashMap<Symbol, SymbolState>,
    out_tx: &mpsc::Sender<BookEvent>,
    rest: &Arc<BybitRest>,
    snap_tx: &mpsc::Sender<SnapshotMsg>,
) -> std::result::Result<(), &'static str> {
    let msg_type = json
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let event_time: u64 = json.get("ts").and_then(|v| v.as_u64()).unwrap_or(0);

    let data = json.get("data").ok_or("no data")?;
    let book: BybitWsOrderBook =
        serde_json::from_value(data.clone()).map_err(|_| "parse book")?;

    let symbol = bybit_symbol_to_unified(&book.s);
    let bids: Vec<(Decimal, Decimal)> = book
        .b
        .iter()
        .filter_map(|p| parse_level(p))
        .collect();
    let asks: Vec<(Decimal, Decimal)> = book
        .a
        .iter()
        .filter_map(|p| parse_level(p))
        .collect();
    let u = book.u;

    let state = states.entry(symbol.clone()).or_insert_with(SymbolState::new);

    // snapshot ИЛИ delta с u==1 — оба требуют полного сброса локальной книги
    // (см. Bybit V5 docs: u==1 в delta = depth/orderbook level change).
    if msg_type == "snapshot" || u == 1 {
        let mut new_book = LocalOrderBook::with_max_per_side(TOP_LEVELS);
        new_book.set_snapshot(bids.iter().copied(), asks.iter().copied(), u);

        let prev_book = std::mem::take(&mut state.book);
        state.book = new_book;
        state.last_u = u;
        state.buffer.clear();
        state.bootstrap_in_flight = false;

        info!(
            symbol = %symbol,
            levels_bids = state.book.bids.len(),
            levels_asks = state.book.asks.len(),
            u,
            was_resync = prev_book.last_update_id > 0,
            kind = msg_type,
            "Bybit Spot: local book initialized"
        );

        let ob = if prev_book.last_update_id > 0 {
            let (b, a) = state.book.diff_against_prev(&prev_book, TOP_LEVELS);
            OrderBook {
                exchange: ExchangeId::BybitSpot,
                symbol,
                bids: b,
                asks: a,
                timestamp_ms: event_time,
                sequence: Some(u),
            }
        } else {
            state
                .book
                .to_orderbook(ExchangeId::BybitSpot, symbol, event_time, TOP_LEVELS)
        };
        let _ = out_tx.send(BookEvent::Book(ob)).await;
        return Ok(());
    }

    // type == "delta", u > 1
    if !state.book.ready {
        if state.buffer.len() < MAX_BUFFER {
            state.buffer.push_back(BufferedDelta {
                u,
                bids,
                asks,
                event_time,
            });
        }
        if !state.bootstrap_in_flight {
            state.bootstrap_in_flight = true;
            spawn_bootstrap(symbol.clone(), rest.clone(), snap_tx.clone());
        }
        return Ok(());
    }

    // Stale событие (TCP race с REST snapshot'ом и т.п.).
    if u <= state.last_u {
        return Ok(());
    }

    // Gap: u должен быть == last_u + 1.
    if u != state.last_u + 1 {
        state.resync_count += 1;
        warn!(
            symbol = %symbol,
            local_u = state.last_u,
            event_u = u,
            resync_count = state.resync_count,
            "Bybit Spot: sequence gap, triggering re-sync"
        );
        state.book.ready = false;
        state.buffer.clear();
        state.buffer.push_back(BufferedDelta {
            u,
            bids,
            asks,
            event_time,
        });
        // До ресинка шард по символу молчит — книга потребителя не сшита.
        let _ = out_tx
            .send(BookEvent::Stale {
                exchange: ExchangeId::BybitSpot,
                symbols: vec![symbol.clone()],
                reason: StaleReason::SequenceGap,
            })
            .await;
        if !state.bootstrap_in_flight {
            state.bootstrap_in_flight = true;
            spawn_bootstrap(symbol, rest.clone(), snap_tx.clone());
        }
        return Ok(());
    }

    state.book.apply_diff(bids.iter().copied(), asks.iter().copied(), u);
    state.last_u = u;

    let ob = OrderBook {
        exchange: ExchangeId::BybitSpot,
        symbol,
        bids: bids.iter().map(|(p, q)| Level::new(*p, *q)).collect(),
        asks: asks.iter().map(|(p, q)| Level::new(*p, *q)).collect(),
        timestamp_ms: event_time,
        sequence: Some(u),
    };
    let _ = out_tx.send(BookEvent::Book(ob)).await;
    Ok(())
}

async fn handle_snapshot(
    snap: SnapshotMsg,
    states: &mut HashMap<Symbol, SymbolState>,
    out_tx: &mpsc::Sender<BookEvent>,
) {
    let Some(state) = states.get_mut(&snap.symbol) else {
        return;
    };
    state.bootstrap_in_flight = false;

    if state.book.ready {
        return;
    }

    let prev_book = std::mem::take(&mut state.book);
    let mut new_book = LocalOrderBook::with_max_per_side(TOP_LEVELS);
    new_book.set_snapshot(
        snap.bids.iter().copied(),
        snap.asks.iter().copied(),
        snap.last_u,
    );

    let mut last_event_time = 0u64;
    while let Some(ev) = state.buffer.pop_front() {
        if ev.u <= new_book.last_update_id {
            continue;
        }
        last_event_time = ev.event_time;
        new_book.apply_diff(
            ev.bids.iter().copied(),
            ev.asks.iter().copied(),
            ev.u,
        );
    }

    info!(
        symbol = %snap.symbol,
        levels_bids = new_book.bids.len(),
        levels_asks = new_book.asks.len(),
        last_u = new_book.last_update_id,
        was_resync = prev_book.last_update_id > 0,
        "Bybit Spot: REST bootstrap applied"
    );
    state.last_u = new_book.last_update_id;
    state.book = new_book;
    state.resync_count = 0;

    let ts = if last_event_time > 0 { last_event_time } else { 0 };
    let ob = if prev_book.last_update_id > 0 {
        let (bids, asks) = state.book.diff_against_prev(&prev_book, TOP_LEVELS);
        OrderBook {
            exchange: ExchangeId::BybitSpot,
            symbol: snap.symbol.clone(),
            bids,
            asks,
            timestamp_ms: ts,
            sequence: Some(state.book.last_update_id),
        }
    } else {
        state
            .book
            .to_orderbook(ExchangeId::BybitSpot, snap.symbol.clone(), ts, TOP_LEVELS)
    };
    let _ = out_tx.send(BookEvent::Book(ob)).await;
}

fn spawn_bootstrap(
    symbol: Symbol,
    rest: Arc<BybitRest>,
    snap_tx: mpsc::Sender<SnapshotMsg>,
) {
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            // Шард вышел — снапшот больше некому применять.
            if snap_tx.is_closed() {
                return;
            }
            // Bybit spot REST max limit = 200.
            match rest.orderbook(&symbol, 200).await {
                Ok(ob) => {
                    let bids: Vec<(Decimal, Decimal)> =
                        ob.bids.iter().map(|l| (l.price, l.qty)).collect();
                    let asks: Vec<(Decimal, Decimal)> =
                        ob.asks.iter().map(|l| (l.price, l.qty)).collect();
                    let Some(seq) = ob.sequence else {
                        warn!(symbol = %symbol, "Bybit Spot snapshot missing sequence, retrying");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                        continue;
                    };
                    let _ = snap_tx
                        .send(SnapshotMsg {
                            symbol,
                            last_u: seq,
                            bids,
                            asks,
                        })
                        .await;
                    return;
                }
                Err(e) => {
                    warn!(
                        symbol = %symbol,
                        error = %e,
                        backoff_ms = backoff.as_millis() as u64,
                        "Bybit Spot REST snapshot failed"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                }
            }
        }
    });
}

fn parse_level(raw: &[String; 2]) -> Option<(Decimal, Decimal)> {
    let price = Decimal::from_str(&raw[0]).ok()?;
    let qty = Decimal::from_str(&raw[1]).ok()?;
    Some((price, qty))
}

#[cfg(test)]
mod tests {
    //! Отметки `Stale`: обрыв соединения — все книги шарда, разрыв `u` —
    //! книга символа, раньше любого эмита.
    use super::*;

    fn btc() -> Symbol {
        Symbol::new("BTC", "USDT")
    }

    fn book(kind: &str, u: u64) -> serde_json::Value {
        serde_json::json!({
            "topic": "orderbook.1000.BTCUSDT", "type": kind, "ts": 1,
            "data": {"s": "BTCUSDT", "b": [["100", "1"]], "a": [["101", "1"]], "u": u, "seq": u}
        })
    }

    fn rest() -> Arc<BybitRest> {
        Arc::new(BybitRest::new(&ExchangeConfig::default()))
    }

    /// Ожидаемая отметка `Stale` по BTC.
    fn assert_stale(event: Option<BookEvent>, reason: StaleReason) {
        match event {
            Some(BookEvent::Stale {
                symbols,
                reason: got,
                ..
            }) => {
                assert_eq!(symbols, vec![btc()]);
                assert_eq!(got, reason);
            }
            other => panic!("ждали Stale({reason:?}), пришло {other:?}"),
        }
    }

    #[tokio::test]
    async fn disconnect_marks_all_shard_books_stale() {
        let frames: BoxStream<WsFrame<serde_json::Value>> = Box::pin(futures::stream::iter([
            WsFrame::Data(book("snapshot", 10)),
            WsFrame::Disconnected,
        ]));
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);
        // Сырой стрим кончился — шард выходит сам.
        maintain_shard(frames, out_tx, rest()).await;
        assert!(matches!(out_rx.recv().await, Some(BookEvent::Book(_))));
        assert_stale(out_rx.recv().await, StaleReason::Disconnected);
        assert!(out_rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn sequence_gap_marks_book_stale_before_any_emit() {
        let mut states = HashMap::new();
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);
        // Канал снапшотов закрыт — ресинк не ходит в сеть.
        let (snap_tx, snap_rx) = mpsc::channel::<SnapshotMsg>(1);
        drop(snap_rx);
        let rest = rest();
        handle_ws_event(&book("snapshot", 10), &mut states, &out_tx, &rest, &snap_tx)
            .await
            .unwrap();
        assert!(matches!(out_rx.try_recv(), Ok(BookEvent::Book(_))));
        // За u=10 пришла дельта u=12 — дыра.
        handle_ws_event(&book("delta", 12), &mut states, &out_tx, &rest, &snap_tx)
            .await
            .unwrap();
        assert!(!states[&btc()].book.ready);
        assert_stale(out_rx.try_recv().ok(), StaleReason::SequenceGap);
        assert!(out_rx.try_recv().is_err(), "книга эмитнута до ресинка");
    }
}
