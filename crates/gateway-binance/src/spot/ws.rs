use crate::liquidity::spot_ranks;
use crate::rate_limit::spot_limiter;
use crate::spot::mapper::*;
use crate::spot::rest::BinanceRest;
use crate::SnapshotDepth;
use futures::{SinkExt, StreamExt};
use gateway_core::LocalOrderBook;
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

/// Сколько уровней отдаём в каждом snapshot/diff emit'е.
/// Сколько уровней из локальной книги отдавать наружу в OrderBook stream.
/// 1000 — отдаём всю поддерживаемую LocalOrderBook'ом глубину. На pair'ах с
/// тонким тиком (DOGE/SHIB/PEPE) 200 уровней покрывали лишь ±0.2% от mid,
/// и плотности глубже не видны. На толстом тике (BTC/ETH) 1000 уровней
/// покрывают ±2-5%. Память: 1000 × ~600 символов × 2 стороны × ~64 байта
/// ≈ 75 MB на одну биржу (spot или futures); контейнер на 2G справляется.
const TOP_LEVELS: usize = 1000;

/// Максимальный размер буфера diff'ов на символ во время ожидания snapshot'а.
/// При нормальном rate ~10 событий/сек, 600 событий = ~60 сек ожидания —
/// этого с запасом хватает на любой rate-limited bootstrap.
// 4096→16384 (C): дольше bridging snapshot→live при re-sync под burst'ом.
const MAX_BUFFER: usize = 16384;
/// После стольких подряд неудачных bootstrap'ов считаем книгу безнадёжно
/// протухшей и эмитим purge (qty=0 по ранее отданным уровням), чтобы
/// downstream снял зомби, вместо показа их до следующего успешного re-sync.
const PURGE_AFTER_FAILURES: u32 = 3;

const WS_URL: &str = "wss://stream.binance.com:9443/ws";

/// Maximum number of streams per single WebSocket connection.
/// Binance allows up to 1024 for spot but we use a lower limit
/// for better stability and load distribution.
const MAX_STREAMS_PER_CONNECTION: usize = 100;

// ---------------------------------------------------------------------------
// Core helper
// ---------------------------------------------------------------------------

/// Connect to a Binance WebSocket endpoint, optionally send a SUBSCRIBE message,
/// and return a [`BoxStream`] that yields parsed JSON values.
///
/// If `streams` is non-empty a SUBSCRIBE frame is sent after connecting.
/// For combined-stream URLs the subscription is implicit in the URL query string,
/// so pass an empty `Vec`.
///
/// The connection is automatically re-established with exponential back-off
/// whenever the remote side disconnects.
///
/// Кадры идут как `WsFrame::Data`; на каждом обрыве, перед реконнектом, —
/// одна отметка `WsFrame::Disconnected` (стримам без книг — `ws_data`).
async fn subscribe_and_stream(
    url: &str,
    streams: Vec<String>,
) -> Result<BoxStream<WsFrame<serde_json::Value>>> {
    let url = url.to_string();

    let (ws_stream, _) = connect_timeout(connect_async(&url))
        .await
        .map_err(|e| GatewayError::WebSocket {
            exchange: ExchangeId::BinanceSpot,
            message: e.to_string(),
        })?;

    let (mut write, read) = ws_stream.split();

    // Send SUBSCRIBE message when using the single-stream endpoint.
    if !streams.is_empty() {
        let sub = serde_json::json!({
            "method": "SUBSCRIBE",
            "params": streams.clone(),
            "id": 1
        });
        write
            .send(Message::text(sub.to_string()))
            .await
            .map_err(|e| GatewayError::WebSocket {
                exchange: ExchangeId::BinanceSpot,
                message: e.to_string(),
            })?;
    }

    // 8192→32768 (C): больше запас Layer-1 relief-клапана до дропа depth-фрейма.
    let (tx, rx) = mpsc::channel::<WsFrame<serde_json::Value>>(32768);

    tokio::spawn(async move {
        let mut write = write;
        let mut read = read;
        let mut backoff = Duration::from_secs(1);
        let mut dropped: u64 = 0;
        let mut ping_interval = tokio::time::interval(Duration::from_secs(30));
        ping_interval.tick().await; // skip first immediate tick
        let mut idle = ReadIdle::new(WS_READ_IDLE_TIMEOUT);

        'outer: loop {
            // ---- message read loop with periodic ping ----
            loop {
                // biased: ping раньше чтения — поток данных его не вытеснит;
                // дедлайн тишины последним — при готовом кадре он не выигрывает.
                tokio::select! {
                    biased;
                    // Потребитель бросил стрим — закрываем соединение сразу.
                    _ = tx.closed() => break 'outer,
                    _ = ping_interval.tick() => {
                        if write.send(Message::Ping(vec![].into())).await.is_err() {
                            warn!("Binance WS ping send failed");
                            break;
                        }
                    }
                    msg = read.next() => {
                        idle.touch();
                        match msg {
                            Some(Ok(Message::Text(text))) => {
                                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                                    if json.get("result").is_some() && json.get("id").is_some() {
                                        continue;
                                    }
                                    // Layer 1: never block the read/ping loop on a slow
                                    // downstream — blocking stalls pongs → binance RST →
                                    // mass re-sync storm → stale-book zombies. Drop on
                                    // full; pulpo's sequence validation re-syncs the
                                    // affected symbol cleanly (self-healing), no reset.
                                    match tx.try_send(WsFrame::Data(json)) {
                                        Ok(()) => {}
                                        Err(mpsc::error::TrySendError::Full(_)) => {
                                            dropped += 1;
                                            if dropped % 1000 == 1 {
                                                warn!(
                                                    dropped,
                                                    "Binance Spot WS: downstream full, dropping depth frame (will re-sync)"
                                                );
                                            }
                                        }
                                        Err(mpsc::error::TrySendError::Closed(_)) => {
                                            break 'outer;
                                        }
                                    }
                                }
                            }
                            Some(Ok(Message::Ping(data))) => {
                                if write.send(Message::Pong(data)).await.is_err() {
                                    warn!("Binance WS pong send failed");
                                    break;
                                }
                            }
                            Some(Ok(Message::Close(_))) => {
                                warn!("Binance WS connection closed");
                                break;
                            }
                            Some(Err(e)) => {
                                warn!(
                                    streams = streams.len(),
                                    first = streams.first().map(String::as_str).unwrap_or_default(),
                                    "Binance WS error: {}",
                                    e
                                );
                                break;
                            }
                            None => {
                                warn!("Binance WS stream ended unexpectedly");
                                break;
                            }
                            _ => {}
                        }
                    }
                    _ = idle.expired() => {
                        warn!(
                            streams = streams.len(),
                            idle_secs = idle.timeout().as_secs(),
                            "Binance Spot WS: no frames, connection presumed dead — reconnecting"
                        );
                        break;
                    }
                }
            }

            // Отметка обрыва — после всех принятых кадров: шард объявит свои
            // книги несшитыми. `send`, а не `try_send`: потерять отметку
            // нельзя, а чтение сейчас всё равно стоит.
            if tx.send(WsFrame::Disconnected).await.is_err() {
                break 'outer;
            }

            // ---- reconnect with exponential back-off ----
            loop {
                if tx.is_closed() {
                    break 'outer;
                }
                warn!("Binance WS reconnecting in {backoff:?}…");
                tokio::time::sleep(backoff).await;
                match connect_timeout(connect_async(&url)).await {
                    Ok((ws, _)) => {
                        let (mut new_write, new_read) = ws.split();
                        if !streams.is_empty() {
                            let sub = serde_json::json!({
                                "method": "SUBSCRIBE",
                                "params": streams.clone(),
                                "id": 1
                            });
                            if new_write
                                .send(Message::text(sub.to_string()))
                                .await
                                .is_err()
                            {
                                warn!("Binance WS subscribe failed after reconnect");
                                backoff = (backoff * 2).min(Duration::from_secs(30));
                                continue;
                            }
                        }
                        write = new_write;
                        read = new_read;
                        backoff = Duration::from_secs(1);
                        ping_interval.reset();
                        idle.touch();
                        info!("Binance WS reconnected");
                        break;
                    }
                    Err(e) => {
                        warn!("Binance WS reconnect failed: {}", e);
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                }
            }
        }
        debug!("Binance WS stream ended");
    });

    Ok(Box::pin(ReceiverStream::new(rx)))
}

// ---------------------------------------------------------------------------
// Single-symbol streams
// ---------------------------------------------------------------------------

/// Stream incremental order-book depth updates for a single symbol.
pub async fn stream_orderbook(
    _config: &ExchangeConfig,
    symbol: &Symbol,
) -> Result<BoxStream<OrderBook>> {
    let stream_name = format!("{}@depth@100ms", unified_to_binance(symbol).to_lowercase());
    let raw = ws_data(subscribe_and_stream(WS_URL, vec![stream_name]).await?);

    Ok(Box::pin(raw.filter_map(|json| async move {
        let raw: BinanceWsDepthRaw = serde_json::from_value(json).ok()?;
        Some(raw.into_orderbook())
    })))
}

/// Stream real-time trades for a single symbol.
pub async fn stream_trades(_config: &ExchangeConfig, symbol: &Symbol) -> Result<BoxStream<Trade>> {
    let stream_name = format!("{}@trade", unified_to_binance(symbol).to_lowercase());
    let raw = ws_data(subscribe_and_stream(WS_URL, vec![stream_name]).await?);

    Ok(Box::pin(raw.filter_map(|json| async move {
        let raw: BinanceWsTradeRaw = serde_json::from_value(json).ok()?;
        Some(raw.into_trade())
    })))
}

/// Stream kline/candlestick updates for a single symbol.
pub async fn stream_candles(
    _config: &ExchangeConfig,
    symbol: &Symbol,
    interval: Interval,
) -> Result<BoxStream<Candle>> {
    let stream_name = format!(
        "{}@kline_{}",
        unified_to_binance(symbol).to_lowercase(),
        interval_to_binance(interval)
    );
    let raw = ws_data(subscribe_and_stream(WS_URL, vec![stream_name]).await?);

    Ok(Box::pin(raw.filter_map(|json| async move {
        let raw: BinanceWsKlineMsg = serde_json::from_value(json).ok()?;
        Some(raw.into_candle())
    })))
}

// ---------------------------------------------------------------------------
// Combined (multi-symbol) streams
// ---------------------------------------------------------------------------

/// Stream consistent top-1000 order-book updates for multiple symbols.
///
/// Поддерживает локальный стакан per-symbol по стандартной схеме Binance:
/// 1. Подписывается на `@depth@100ms` (diff-стрим).
/// 2. На первый diff каждого символа — отправляет background REST GET
///    `/api/v3/depth?limit=<depth>` через глобальный rate limiter, ликвидные
///    символы — первыми.
/// 3. Буферизует входящие diff'ы до получения snapshot'а.
/// 4. Валидирует sequence (Spot: `U <= lastUpdateId+1 <= u`).
/// 5. После initial sync отдаёт полный snapshot top-1000 как `OrderBook`.
/// 6. Каждый последующий diff отдаётся как обычный `OrderBook` с пришедшими
///    уровнями (qty=0 для удалений). Эти уровни уже из консистентной книги.
/// 7. На разрывах sequence — re-sync: очистка локальной книги и новый REST
///    snapshot. После re-sync отдаётся diff между старой и новой книгой
///    (удалённые уровни как qty=0).
/// 8. Обрыв соединения шарда — `BookEvent::Stale` всех его книг, разрыв
///    sequence — `Stale` символа, purge — `BookEvent::Purge` (книга очищена,
///    но не сшита). Следующий `Book` символа — книга снова сшита (цепочкой
///    после реконнекта или ресинком).
///
/// Автоматически шардит подписки на несколько WS-соединений
/// (`MAX_STREAMS_PER_CONNECTION` потоков на соединение).
pub async fn stream_orderbook_events_combined(
    config: &ExchangeConfig,
    symbols: &[Symbol],
    depth: SnapshotDepth,
) -> Result<BoxStream<BookEvent>> {
    let all_streams: Vec<String> = symbols
        .iter()
        .map(|s| format!("{}@depth@100ms", unified_to_binance(s).to_lowercase()))
        .collect();

    let num_connections = all_streams.chunks(MAX_STREAMS_PER_CONNECTION).len();
    if num_connections > 1 {
        info!(
            "Binance Spot WS: sharding {} depth streams across {} connections",
            all_streams.len(),
            num_connections
        );
    }

    let rest = Arc::new(BinanceRest::new(config));
    let (out_tx, out_rx) = mpsc::channel::<BookEvent>(8192);

    for chunk in all_streams.chunks(MAX_STREAMS_PER_CONNECTION) {
        let raw = subscribe_and_stream(WS_URL, chunk.to_vec()).await?;
        let shard_tx = out_tx.clone();
        let shard_rest = rest.clone();
        tokio::spawn(maintain_shard(raw, shard_tx, shard_rest, depth));
    }

    Ok(Box::pin(ReceiverStream::new(out_rx)))
}

// ---------------------------------------------------------------------------
// Maintain logic
// ---------------------------------------------------------------------------

/// Одно diff-событие, буферизованное во время ожидания REST snapshot'а.
struct BufferedDiff {
    first_update_id: u64,
    last_update_id: u64,
    bids: Vec<(Decimal, Decimal)>,
    asks: Vec<(Decimal, Decimal)>,
    event_time: u64,
}

/// Состояние одного символа в shard'е.
struct SymbolState {
    book: LocalOrderBook,
    /// События, накопленные пока ждём REST snapshot.
    buffer: VecDeque<BufferedDiff>,
    /// REST snapshot bootstrap уже запущен/был запущен для текущего цикла.
    bootstrap_in_flight: bool,
    /// Сколько раз подряд была re-sync (для exponential backoff log spam).
    resync_count: u32,
    /// Подряд проваленные bootstrap'ы с момента последнего успешного sync
    /// (для purge протухшей книги, Layer 2).
    failed_bootstraps: u32,
}

impl SymbolState {
    fn new() -> Self {
        Self {
            book: LocalOrderBook::with_max_per_side(TOP_LEVELS),
            buffer: VecDeque::new(),
            bootstrap_in_flight: false,
            resync_count: 0,
            failed_bootstraps: 0,
        }
    }
}

/// Результат REST snapshot'а, доставленный maintain task'у.
struct SnapshotMsg {
    symbol: Symbol,
    last_update_id: u64,
    bids: Vec<(Decimal, Decimal)>,
    asks: Vec<(Decimal, Decimal)>,
}

/// Maintain loop одного WS-shard'а.
/// Читает raw JSON events из WS, диспетчит REST snapshot'ы, эмитит OrderBook'и.
async fn maintain_shard(
    mut raw: BoxStream<WsFrame<serde_json::Value>>,
    out_tx: mpsc::Sender<BookEvent>,
    rest: Arc<BinanceRest>,
    depth: SnapshotDepth,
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
                debug!("Binance Spot maintain shard: consumer dropped");
                return;
            }

            // 1. WS diff event или отметка обрыва.
            ev = raw.next() => {
                let Some(frame) = ev else {
                    debug!("Binance Spot maintain shard: ws stream ended");
                    return;
                };
                match frame {
                    WsFrame::Data(json) => {
                        if let Err(e) = handle_ws_event(&json, &mut states, &out_tx, &rest, &snap_tx, depth).await {
                            debug!(error = %e, "binance spot ws event ignored");
                        }
                    }
                    WsFrame::Disconnected => send_disconnected(&states, &out_tx).await,
                }
            }

            // 2. REST snapshot completed.
            Some(snap) = snap_rx.recv() => {
                handle_snapshot(snap, &mut states, &out_tx).await;
            }
        }
    }
}

/// Соединение шарда оборвалось: книги, которые он уже вёл, с этого момента
/// могут расходиться с биржей. Состояние не трогаем — после реконнекта книга
/// сшивается цепочкой `U`/`u` или ресинком по разрыву.
async fn send_disconnected(
    states: &HashMap<Symbol, SymbolState>,
    out_tx: &mpsc::Sender<BookEvent>,
) {
    if states.is_empty() {
        return;
    }
    let _ = out_tx
        .send(BookEvent::Stale {
            exchange: ExchangeId::BinanceSpot,
            symbols: states.keys().cloned().collect(),
            reason: StaleReason::Disconnected,
        })
        .await;
}

async fn handle_ws_event(
    json: &serde_json::Value,
    states: &mut HashMap<Symbol, SymbolState>,
    out_tx: &mpsc::Sender<BookEvent>,
    rest: &Arc<BinanceRest>,
    snap_tx: &mpsc::Sender<SnapshotMsg>,
    depth: SnapshotDepth,
) -> std::result::Result<(), &'static str> {
    // Combined-stream обёртка: { "stream": "...", "data": {...} }.
    let depth_json = json.get("data").unwrap_or(json);
    let raw: BinanceWsDepthRaw =
        serde_json::from_value(depth_json.clone()).map_err(|_| "parse depth")?;

    let symbol = binance_symbol_to_unified(&raw.symbol);
    let bids: Vec<(Decimal, Decimal)> = raw.bids.iter().filter_map(|p| parse_level(p)).collect();
    let asks: Vec<(Decimal, Decimal)> = raw.asks.iter().filter_map(|p| parse_level(p)).collect();

    let state = states
        .entry(symbol.clone())
        .or_insert_with(SymbolState::new);

    if !state.book.ready {
        // Накапливаем буфер до прихода snapshot'а.
        if state.buffer.len() < MAX_BUFFER {
            state.buffer.push_back(BufferedDiff {
                first_update_id: raw.first_update_id,
                last_update_id: raw.last_update_id,
                bids,
                asks,
                event_time: raw.event_time,
            });
        }
        // Если bootstrap не запущен — запускаем.
        if !state.bootstrap_in_flight {
            state.bootstrap_in_flight = true;
            spawn_bootstrap(symbol, rest.clone(), snap_tx.clone(), depth);
        }
        return Ok(());
    }

    // Книга готова — применяем diff с sequence validation.
    let lub = state.book.last_update_id;
    // Устаревшее событие (u <= lub) — молча дропаем. Такое случается,
    // когда WS event'ы отправлены биржей до момента REST snapshot'а, но
    // доставлены TCP-сокетом уже после receive'а snapshot'а.
    if raw.last_update_id <= lub {
        return Ok(());
    }
    let valid = raw.first_update_id <= lub + 1 && raw.last_update_id >= lub + 1;
    if !valid {
        // Gap: re-sync. Сохраняем старую книгу для diff'а,
        // запускаем bootstrap, дальше события буферизуем.
        state.resync_count += 1;
        warn!(
            symbol = %symbol,
            local_lub = lub,
            event_U = raw.first_update_id,
            event_u = raw.last_update_id,
            resync_count = state.resync_count,
            "Binance Spot: sequence gap, triggering re-sync"
        );
        // Очищаем книгу но запоминаем предыдущее состояние внутри bootstrap'а
        // через old book ниже. Здесь же — сохраняем "prev_for_diff" в State.
        state.book.ready = false;
        state.buffer.clear();
        state.buffer.push_back(BufferedDiff {
            first_update_id: raw.first_update_id,
            last_update_id: raw.last_update_id,
            bids,
            asks,
            event_time: raw.event_time,
        });
        // До ресинка шард по символу молчит — книга потребителя не сшита.
        let _ = out_tx
            .send(BookEvent::Stale {
                exchange: ExchangeId::BinanceSpot,
                symbols: vec![symbol.clone()],
                reason: StaleReason::SequenceGap,
            })
            .await;
        if !state.bootstrap_in_flight {
            state.bootstrap_in_flight = true;
            spawn_bootstrap(symbol, rest.clone(), snap_tx.clone(), depth);
        }
        return Ok(());
    }

    // Применяем diff к локальной книге.
    state.book.apply_diff(
        bids.iter().copied(),
        asks.iter().copied(),
        raw.last_update_id,
    );

    // Emit raw diff в выходной стрим.
    let ob = OrderBook {
        exchange: ExchangeId::BinanceSpot,
        symbol,
        bids: bids.iter().map(|(p, q)| Level::new(*p, *q)).collect(),
        asks: asks.iter().map(|(p, q)| Level::new(*p, *q)).collect(),
        timestamp_ms: raw.event_time,
        sequence: Some(raw.last_update_id),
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

    // Sохраняем prev book для diff'а (если был re-sync).
    let mut prev_book = if state.book.ready {
        // Не должно случаться, но если ready=true и пришёл snapshot — игнор.
        return;
    } else {
        std::mem::take(&mut state.book)
    };

    // Устанавливаем новый snapshot.
    let mut new_book = LocalOrderBook::with_max_per_side(TOP_LEVELS);
    new_book.set_snapshot(
        snap.bids.iter().copied(),
        snap.asks.iter().copied(),
        snap.last_update_id,
    );

    // Дренируем буфер с правилом Spot:
    // Найти первый event где U <= snapshot.lastUpdateId+1 AND u >= snapshot.lastUpdateId+1.
    // Все события с u < snapshot.lastUpdateId — выбрасываем как устаревшие.
    let mut bootstrap_failed = false;
    let mut first_applied = false;
    let mut last_event_time = 0u64;
    while let Some(ev) = state.buffer.pop_front() {
        if ev.last_update_id <= new_book.last_update_id {
            // Устаревший event (u <= snap.lastUpdateId) — по Spot docs дропаем.
            continue;
        }
        if !first_applied {
            // Валидируем первый сохранившийся event.
            let lub = new_book.last_update_id;
            if !(ev.first_update_id <= lub + 1 && ev.last_update_id >= lub + 1) {
                // Snapshot слишком старый для буфера — повторяем bootstrap.
                warn!(
                    symbol = %snap.symbol,
                    snap_lub = lub,
                    event_U = ev.first_update_id,
                    event_u = ev.last_update_id,
                    "Binance Spot: snapshot too old vs buffer, retrying"
                );
                bootstrap_failed = true;
                break;
            }
            first_applied = true;
        } else if ev.first_update_id != new_book.last_update_id + 1 {
            // Дальше по Spot docs U каждого события == u предыдущего + 1.
            // Дыра внутри буфера (дроп кадра при полном downstream) иначе
            // молча легла бы в книгу — и она разошлась бы с биржей.
            warn!(
                symbol = %snap.symbol,
                local_lub = new_book.last_update_id,
                event_U = ev.first_update_id,
                "Binance Spot: buffered event chain broken, re-syncing"
            );
            bootstrap_failed = true;
            break;
        }
        last_event_time = ev.event_time;
        new_book.apply_diff(
            ev.bids.iter().copied(),
            ev.asks.iter().copied(),
            ev.last_update_id,
        );
    }

    if bootstrap_failed {
        // Откатываем — оставляем книгу не-ready, перезапускаем bootstrap
        // на следующем WS event. resync_count++ уже в re-sync ветке.
        state.failed_bootstraps += 1;
        // Layer 2: после нескольких подряд провалов книга безнадёжно
        // протухла — эмитим qty=0 по ранее отданным уровням, чтобы
        // density-engine снял зомби (purge один раз при достижении порога).
        if state.failed_bootstraps == PURGE_AFTER_FAILURES && prev_book.last_update_id > 0 {
            let mut empty = LocalOrderBook::with_max_per_side(TOP_LEVELS);
            let (bids, asks) = empty.diff_against_prev(&prev_book, TOP_LEVELS);
            if !bids.is_empty() || !asks.is_empty() {
                warn!(
                    symbol = %snap.symbol,
                    failed = state.failed_bootstraps,
                    "Binance Spot: purging stale book after repeated bootstrap failures"
                );
                let ob = OrderBook {
                    exchange: ExchangeId::BinanceSpot,
                    symbol: snap.symbol.clone(),
                    bids,
                    asks,
                    timestamp_ms: 0,
                    sequence: Some(prev_book.last_update_id),
                };
                // Purge, а не Book: книга очищена, но не сшита — `Stale` разрыва
                // уже отправлен, сшитой её сделает следующий успешный ресинк.
                let _ = out_tx.send(BookEvent::Purge(ob)).await;
            }
            // Потребитель книгу снял — книга гейтвея тоже пуста, но с прежним
            // номером: следующий успешный снимок пойдёт веткой ресинка, и
            // diff против пустой книги пришлёт её целиком. Иначе ресинк против
            // прежней книги прислал бы только разницу, и неизменные уровни у
            // потребителя так и не вернулись бы.
            empty.last_update_id = prev_book.last_update_id;
            prev_book = empty;
        }
        state.book = prev_book; // вернём prev (он не-ready)
        state.buffer.clear();
        return;
    }

    info!(
        symbol = %snap.symbol,
        levels_bids = new_book.bids.len(),
        levels_asks = new_book.asks.len(),
        last_update_id = new_book.last_update_id,
        was_resync = prev_book.last_update_id > 0,
        "Binance Spot: local book initialized"
    );
    state.book = new_book;
    state.resync_count = 0;
    state.failed_bootstraps = 0;

    // Emit полный snapshot/diff.
    let ts = if last_event_time > 0 {
        last_event_time
    } else {
        0
    };
    let ob = if prev_book.last_update_id > 0 {
        // Re-sync: emit diff между prev и new (включая qty=0 для удалённых).
        let (bids, asks) = state.book.diff_against_prev(&prev_book, TOP_LEVELS);
        OrderBook {
            exchange: ExchangeId::BinanceSpot,
            symbol: snap.symbol.clone(),
            bids,
            asks,
            timestamp_ms: ts,
            sequence: Some(state.book.last_update_id),
        }
    } else {
        // Initial: emit полный top-1000.
        state
            .book
            .to_orderbook(ExchangeId::BinanceSpot, snap.symbol.clone(), ts, TOP_LEVELS)
    };
    let _ = out_tx.send(BookEvent::Book(ob)).await;
}

/// Запуск background task'а для REST snapshot'а одного символа.
/// Использует глобальный rate limiter (ликвидные символы — первыми), retry
/// на ошибки.
fn spawn_bootstrap(
    symbol: Symbol,
    rest: Arc<BinanceRest>,
    snap_tx: mpsc::Sender<SnapshotMsg>,
    depth: SnapshotDepth,
) {
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            // Шард вышел — снапшот больше некому применять.
            if snap_tx.is_closed() {
                return;
            }
            let rank = spot_ranks(&rest).await.rank(&symbol);
            spot_limiter().acquire(depth.spot_weight(), rank).await;
            // Пока стояли в очереди лимитера, шард мог выйти — не тратим вес.
            if snap_tx.is_closed() {
                return;
            }
            match rest.orderbook(&symbol, depth.limit()).await {
                Ok(ob) => {
                    let bids: Vec<(Decimal, Decimal)> =
                        ob.bids.iter().map(|l| (l.price, l.qty)).collect();
                    let asks: Vec<(Decimal, Decimal)> =
                        ob.asks.iter().map(|l| (l.price, l.qty)).collect();
                    let Some(seq) = ob.sequence else {
                        warn!(symbol = %symbol, "Binance Spot snapshot missing sequence, retrying");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                        continue;
                    };
                    let _ = snap_tx
                        .send(SnapshotMsg {
                            symbol,
                            last_update_id: seq,
                            bids,
                            asks,
                        })
                        .await;
                    return;
                }
                Err(e) => {
                    warn!(symbol = %symbol, error = %e, backoff_ms = backoff.as_millis() as u64, "Binance Spot REST snapshot failed");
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

/// Stream real-time trades for multiple symbols, automatically
/// sharding subscriptions across several WebSocket connections to stay
/// within Binance limits and avoid connection resets.
pub async fn stream_trades_combined(
    _config: &ExchangeConfig,
    symbols: &[Symbol],
) -> Result<BoxStream<Trade>> {
    let all_streams: Vec<String> = symbols
        .iter()
        .map(|s| format!("{}@trade", unified_to_binance(s).to_lowercase()))
        .collect();

    let num_connections = all_streams.chunks(MAX_STREAMS_PER_CONNECTION).len();
    if num_connections > 1 {
        info!(
            "Binance Spot WS: sharding {} trade streams across {} connections",
            all_streams.len(),
            num_connections
        );
    }

    let mut select_all = futures::stream::SelectAll::new();
    for chunk in all_streams.chunks(MAX_STREAMS_PER_CONNECTION) {
        let raw = ws_data(subscribe_and_stream(WS_URL, chunk.to_vec()).await?);
        let mapped: BoxStream<Trade> = Box::pin(raw.filter_map(|json| async move {
            let trade_json = json.get("data").cloned().unwrap_or(json);
            let raw: BinanceWsTradeRaw = serde_json::from_value(trade_json).ok()?;
            Some(raw.into_trade())
        }));
        select_all.push(mapped);
    }

    Ok(Box::pin(select_all))
}

#[cfg(test)]
mod resync_tests {
    //! Воспроизведение буфера после REST-снимка (Binance Spot): первое
    //! событие перекрывает снимок (U <= lastUpdateId+1 <= u), дальше
    //! U == u предыдущего + 1.
    use super::*;
    use rust_decimal_macros::dec;

    fn sol() -> Symbol {
        Symbol::new("SOL", "USDT")
    }

    fn diff(first: u64, last: u64) -> BufferedDiff {
        BufferedDiff {
            first_update_id: first,
            last_update_id: last,
            bids: vec![(dec!(70), dec!(1))],
            asks: vec![],
            event_time: 1,
        }
    }

    fn snapshot() -> SnapshotMsg {
        SnapshotMsg {
            symbol: sol(),
            last_update_id: 1000,
            bids: vec![(dec!(70), dec!(5))],
            asks: vec![(dec!(71), dec!(5))],
        }
    }

    #[tokio::test]
    async fn overlapping_first_then_contiguous_chain_initializes_book() {
        let mut st = SymbolState::new();
        st.buffer.push_back(diff(990, 995)); // старше снимка — дроп
        st.buffer.push_back(diff(996, 1003)); // перекрывает 1001
        st.buffer.push_back(diff(1004, 1006));
        let mut states = HashMap::from([(sol(), st)]);
        let (out_tx, _out_rx) = mpsc::channel::<BookEvent>(16);
        handle_snapshot(snapshot(), &mut states, &out_tx).await;
        let book = &states[&sol()].book;
        assert!(book.ready);
        assert_eq!(book.last_update_id, 1006);
    }

    /// Зеркало потребителя: применяет все эмиты гейтвея как дифы; возвращает
    /// всё принятое по порядку.
    fn drain_into(
        mirror: &mut LocalOrderBook,
        out_rx: &mut mpsc::Receiver<BookEvent>,
    ) -> Vec<BookEvent> {
        let mut events = Vec::new();
        while let Ok(event) = out_rx.try_recv() {
            if let BookEvent::Book(ob) | BookEvent::Purge(ob) = &event {
                mirror.apply_diff(
                    ob.bids.iter().map(|l| (l.price, l.qty)),
                    ob.asks.iter().map(|l| (l.price, l.qty)),
                    ob.sequence.unwrap_or(0),
                );
            }
            events.push(event);
        }
        events
    }

    fn depth(first: u64, last: u64) -> serde_json::Value {
        serde_json::json!({
            "e": "depthUpdate", "E": 1, "s": "SOLUSDT",
            "U": first, "u": last,
            "b": [["70", "2"]], "a": []
        })
    }

    /// Ожидаемая отметка `Stale` одного символа.
    fn assert_stale(event: Option<BookEvent>, reason: StaleReason) {
        match event {
            Some(BookEvent::Stale {
                symbols,
                reason: got,
                ..
            }) => {
                assert_eq!(symbols, vec![sol()]);
                assert_eq!(got, reason);
            }
            other => panic!("ждали Stale({reason:?}), пришло {other:?}"),
        }
    }

    #[tokio::test]
    async fn sequence_gap_marks_book_stale_before_any_emit() {
        let mut states = HashMap::from([(sol(), SymbolState::new())]);
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);
        handle_snapshot(snapshot(), &mut states, &out_tx).await;
        assert!(matches!(out_rx.try_recv(), Ok(BookEvent::Book(_))));
        // Канал снапшотов закрыт — ресинк не ходит в сеть.
        let rest = Arc::new(BinanceRest::new(&ExchangeConfig::default()));
        let (snap_tx, snap_rx) = mpsc::channel::<SnapshotMsg>(1);
        drop(snap_rx);
        // Книга на 1000, событие начинается с 1005 — дыра.
        handle_ws_event(
            &depth(1005, 1008),
            &mut states,
            &out_tx,
            &rest,
            &snap_tx,
            SnapshotDepth::default(),
        )
        .await
        .unwrap();
        assert!(!states[&sol()].book.ready);
        assert_stale(out_rx.try_recv().ok(), StaleReason::SequenceGap);
        assert!(out_rx.try_recv().is_err(), "книга эмитнута до ресинка");
    }

    #[tokio::test]
    async fn disconnect_marks_all_shard_books_stale() {
        let mut states = HashMap::from([(sol(), SymbolState::new())]);
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);
        handle_snapshot(snapshot(), &mut states, &out_tx).await;
        assert!(matches!(out_rx.try_recv(), Ok(BookEvent::Book(_))));
        send_disconnected(&states, &out_tx).await;
        assert_stale(out_rx.try_recv().ok(), StaleReason::Disconnected);
        // Книгу не сбрасываем: после реконнекта она сшивается цепочкой.
        assert!(states[&sol()].book.ready);
        // Шард без книг отметку не шлёт.
        send_disconnected(&HashMap::new(), &out_tx).await;
        assert!(out_rx.try_recv().is_err());
    }

    /// Регрессия: после purge (три несшитых снимка подряд) потребитель снял
    /// книгу, а гейтвей держал прежнюю, и успешный ресинк присылал только
    /// разницу — неизменные уровни у потребителя не возвращались. После
    /// purge и ресинка зеркало потребителя совпадает с книгой гейтвея, в
    /// том числе когда книга на бирже не изменилась.
    #[tokio::test]
    async fn regression_resync_after_purge_restores_consumer_book() {
        let mut states = HashMap::from([(sol(), SymbolState::new())]);
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(64);
        let mut mirror = LocalOrderBook::new();
        handle_snapshot(snapshot(), &mut states, &out_tx).await;
        drain_into(&mut mirror, &mut out_rx);
        assert!(!mirror.asks.is_empty());

        // Книга не сшита по настоящему разрыву: на 1000, событие с 1005
        // (канал снапшотов закрыт — ресинк не ходит в сеть).
        let rest = Arc::new(BinanceRest::new(&ExchangeConfig::default()));
        let (snap_tx, snap_rx) = mpsc::channel::<SnapshotMsg>(1);
        drop(snap_rx);
        handle_ws_event(
            &depth(1005, 1008),
            &mut states,
            &out_tx,
            &rest,
            &snap_tx,
            SnapshotDepth::default(),
        )
        .await
        .unwrap();
        for _ in 0..PURGE_AFTER_FAILURES {
            let st = states.get_mut(&sol()).expect("symbol state");
            st.buffer.push_back(diff(996, 1003));
            st.buffer.push_back(diff(1008, 1010));
            handle_snapshot(snapshot(), &mut states, &out_tx).await;
        }
        let events = drain_into(&mut mirror, &mut out_rx);
        assert!(
            mirror.bids.is_empty() && mirror.asks.is_empty(),
            "purge снял книгу у потребителя"
        );
        // Контракт: Stale разрыва, затем Purge — книга очищена, но не сшита.
        assert!(
            matches!(
                events.as_slice(),
                [BookEvent::Stale { .. }, BookEvent::Purge(_)]
            ),
            "ждали [Stale, Purge], пришло {events:?}"
        );
        assert_stale(events.into_iter().next(), StaleReason::SequenceGap);

        let same_book = SnapshotMsg {
            last_update_id: 2000,
            ..snapshot()
        };
        handle_snapshot(same_book, &mut states, &out_tx).await;
        let events = drain_into(&mut mirror, &mut out_rx);
        assert!(
            matches!(events.as_slice(), [BookEvent::Book(_)]),
            "ресинк — Book: книга снова сшита, пришло {events:?}"
        );
        let book = &states[&sol()].book;
        assert!(book.ready);
        assert_eq!(
            (&mirror.bids, &mirror.asks),
            (&book.bids, &book.asks),
            "зеркало потребителя после purge и ресинка = книга гейтвея"
        );
    }

    #[tokio::test]
    async fn gap_inside_buffer_fails_bootstrap() {
        let mut st = SymbolState::new();
        st.buffer.push_back(diff(996, 1003));
        // 1004..1007 потерян — следующее событие начинается с 1008.
        st.buffer.push_back(diff(1008, 1010));
        let mut states = HashMap::from([(sol(), st)]);
        let (out_tx, _out_rx) = mpsc::channel::<BookEvent>(16);
        handle_snapshot(snapshot(), &mut states, &out_tx).await;
        let st = &states[&sol()];
        assert!(!st.book.ready, "дыра внутри буфера легла в книгу");
        assert_eq!(st.failed_bootstraps, 1);
    }
}

#[cfg(test)]
mod disconnect_tests {
    //! Отметка обрыва в сыром канале: сервер отдал кадр и закрыл
    //! соединение — стрим даёт кадр, затем `WsFrame::Disconnected`.
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn closed_connection_yields_data_then_disconnect_mark() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.send(Message::text(r#"{"e":"depthUpdate"}"#))
                .await
                .unwrap();
            ws.close(None).await.unwrap();
            // Реконнект клиента повиснет в очереди accept — тесту он не нужен.
            std::future::pending::<()>().await;
        });

        let mut stream = subscribe_and_stream(&format!("ws://{addr}"), Vec::new())
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("первый кадр не пришёл");
        assert!(matches!(first, Some(WsFrame::Data(_))));
        let mark = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("отметка обрыва не пришла");
        assert!(matches!(mark, Some(WsFrame::Disconnected)));
    }
}
