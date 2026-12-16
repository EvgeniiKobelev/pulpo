use crate::spot::mapper::*;
use futures::{SinkExt, StreamExt};
use gateway_core::*;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

const WS_URL: &str = "wss://api.gateio.ws/ws/v4/";
const EXCHANGE: ExchangeId = ExchangeId::Gate;

/// Канал стакана: Order Book V2, поток `ob.{pair}.400` — 400 уровней на
/// сторону, тик 100 мс; первое сообщение — полный снимок, дальше дельты.
const OBU_CHANNEL: &str = "spot.obu";
/// Глубина потока `spot.obu` (бывает только 400 и 50). Эмитим всю.
const TOP_LEVELS: usize = 400;

/// Потоков `spot.obu` в одном запросе подписки. Замер 14.12.2026: одиночные
/// подписки подряд рвут соединение (1006) или молча теряются, пакеты по 50
/// в одном `payload` при параллельном чтении подтверждаются все.
const OBU_SUB_BATCH: usize = 50;
/// Пауза между пакетами подписки (с ней в замере прошёл весь фид, 1970 пар).
const OBU_SUB_PACE: Duration = Duration::from_millis(200);
/// Начало текста отказа подписки на неизвестную пару (проверено вживую
/// 16.12.2026): Gate отклоняет такой пакет целиком.
const UNKNOWN_PAIR_ERROR: &str = "unknown currency pair: ";

/// Сколько ждём полный снимок после переподписки на разрыве `U/u`, прежде
/// чем переподписаться снова; дальше ожидание удваивается до
/// `RESUB_BACKOFF_MAX`. Снимок приходит за доли секунды — 10 с означают
/// потерянную подписку.
const RESUB_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
const RESUB_BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Как часто проверяем потоки, ждущие снимок: тихая книга молчит до 35 с
/// и иначе не дала бы повода повторить потерянную переподписку.
const RESUB_CHECK_INTERVAL: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Core helper
// ---------------------------------------------------------------------------

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Build a Gate.io WS request (`subscribe` / `unsubscribe`).
fn make_request(channel: &str, event: &str, payload: Vec<serde_json::Value>) -> String {
    serde_json::json!({
        "time": now_secs(),
        "channel": channel,
        "event": event,
        "payload": payload
    })
    .to_string()
}

/// Build a Gate.io WS subscription message.
fn make_sub(channel: &str, payload: Vec<serde_json::Value>) -> String {
    make_request(channel, "subscribe", payload)
}

fn make_unsub(channel: &str, payload: Vec<serde_json::Value>) -> String {
    make_request(channel, "unsubscribe", payload)
}

/// Build a Gate.io WS ping message.
fn make_ping() -> String {
    serde_json::json!({
        "time": now_secs(),
        "channel": "spot.ping"
    })
    .to_string()
}

/// Connect to the Gate.io public spot WebSocket, subscribe to the given
/// channel + payload, and return a [`BoxStream`] that yields parsed JSON
/// `"result"` objects for update events only (ping/pong and subscribe
/// confirmations are filtered).
///
/// The connection is automatically re-established with exponential back-off.
async fn subscribe_and_stream(
    channel: &str,
    payload: Vec<serde_json::Value>,
) -> Result<BoxStream<serde_json::Value>> {
    let sub_msg = make_sub(channel, payload.clone());
    let channel_owned = channel.to_string();

    let (ws_stream, _) = connect_timeout(connect_async(WS_URL))
        .await
        .map_err(|e| GatewayError::WebSocket {
            exchange: EXCHANGE,
            message: e.to_string(),
        })?;

    let (mut write, read) = ws_stream.split();

    // Send SUBSCRIBE message.
    write
        .send(Message::text(sub_msg.clone()))
        .await
        .map_err(|e| GatewayError::WebSocket {
            exchange: EXCHANGE,
            message: e.to_string(),
        })?;

    let (tx, rx) = mpsc::channel::<serde_json::Value>(1024);

    tokio::spawn(async move {
        let mut write = write;
        let mut read = read;
        let mut backoff = Duration::from_secs(1);
        let mut idle = ReadIdle::new(WS_READ_IDLE_TIMEOUT);

        'outer: loop {
            // Send initial ping for this connection.
            let _ = write.send(Message::text(make_ping())).await;
            let mut ping_interval = tokio::time::interval(Duration::from_secs(20));
            ping_interval.tick().await; // skip first tick
            idle.touch();

            // ---- message read loop with periodic ping ----
            loop {
                tokio::select! {
                    biased;
                    // Потребитель бросил стрим — закрываем соединение сразу.
                    _ = tx.closed() => break 'outer,
                    _ = ping_interval.tick() => {
                        if write.send(Message::text(make_ping())).await.is_err() {
                            break; // reconnect
                        }
                    }
                    msg = read.next() => {
                        idle.touch();
                        match msg {
                            Some(Ok(Message::Text(text))) => {
                                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                                    // Skip pong responses
                                    if json.get("channel").and_then(|v| v.as_str()) == Some("spot.pong") {
                                        continue;
                                    }
                                    // Skip subscribe/unsubscribe confirmations
                                    let event = json.get("event").and_then(|v| v.as_str()).unwrap_or("");
                                    if event == "subscribe" || event == "unsubscribe" {
                                        continue;
                                    }
                                    // Only forward "update" events with a "result" field
                                    if event == "update" && json.get("result").is_some() {
                                        if tx.send(json).await.is_err() {
                                            break 'outer;
                                        }
                                    }
                                }
                            }
                            Some(Ok(Message::Ping(data))) => {
                                let _ = write.send(Message::Pong(data)).await;
                            }
                            Some(Ok(Message::Close(_))) => {
                                warn!("Gate WS connection closed");
                                break;
                            }
                            Some(Err(e)) => {
                                warn!("Gate WS error: {}", e);
                                break;
                            }
                            None => {
                                warn!("Gate WS stream ended unexpectedly");
                                break;
                            }
                            _ => {}
                        }
                    }
                    _ = idle.expired() => {
                        warn!(
                            idle_secs = idle.timeout().as_secs(),
                            "Gate WS: no frames, connection presumed dead — reconnecting"
                        );
                        break;
                    }
                }
            }

            // ---- reconnect with exponential back-off ----
            loop {
                if tx.is_closed() {
                    break 'outer;
                }
                warn!("Gate WS reconnecting in {backoff:?}…");
                tokio::time::sleep(backoff).await;
                match connect_timeout(connect_async(WS_URL)).await {
                    Ok((ws, _)) => {
                        let (mut new_write, new_read) = ws.split();
                        let sub = make_sub(&channel_owned, payload.clone());
                        if new_write
                            .send(Message::text(sub))
                            .await
                            .is_err()
                        {
                            warn!("Gate WS subscribe failed after reconnect");
                            backoff = (backoff * 2).min(Duration::from_secs(30));
                            continue;
                        }
                        write = new_write;
                        read = new_read;
                        backoff = Duration::from_secs(1);
                        info!("Gate WS reconnected");
                        break;
                    }
                    Err(e) => {
                        warn!("Gate WS reconnect failed: {}", e);
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                }
            }
        }
        debug!("Gate WS stream ended");
    });

    Ok(Box::pin(ReceiverStream::new(rx)))
}

// ---------------------------------------------------------------------------
// Single-symbol streams
// ---------------------------------------------------------------------------

/// Стакан одного символа — батч из одного символа, та же семантика дифов.
pub async fn stream_orderbook(
    config: &ExchangeConfig,
    symbol: &Symbol,
) -> Result<BoxStream<OrderBook>> {
    Ok(books_only(
        stream_orderbook_events_batch(config, std::slice::from_ref(symbol)).await?,
    ))
}

/// Stream real-time trades for a single symbol.
pub async fn stream_trades(
    _config: &ExchangeConfig,
    symbol: &Symbol,
) -> Result<BoxStream<Trade>> {
    let pair = unified_to_gate(symbol);
    let payload = vec![serde_json::Value::String(pair)];
    let raw_stream = subscribe_and_stream("spot.trades", payload).await?;

    Ok(Box::pin(raw_stream.filter_map(|json| async move {
        let result = json.get("result")?;
        let raw: GateWsTradeResult = serde_json::from_value(result.clone()).ok()?;
        Some(raw.into_trade())
    })))
}

/// Stream kline/candlestick updates for a single symbol.
pub async fn stream_candles(
    _config: &ExchangeConfig,
    symbol: &Symbol,
    interval: Interval,
) -> Result<BoxStream<Candle>> {
    let pair = unified_to_gate(symbol);
    let iv = interval_to_gate_ws(interval);
    let payload = vec![
        serde_json::Value::String(iv.into()),
        serde_json::Value::String(pair),
    ];
    let raw_stream = subscribe_and_stream("spot.candlesticks", payload).await?;

    Ok(Box::pin(raw_stream.filter_map(|json| async move {
        let result = json.get("result")?;
        let raw: GateWsCandleResult = serde_json::from_value(result.clone()).ok()?;
        raw.into_candle()
    })))
}

// ---------------------------------------------------------------------------
// Batch (multi-symbol) streams
// ---------------------------------------------------------------------------

/// Стрим консистентного стакана (400 уровней) для множества символов через
/// канал `spot.obu` (Order Book V2) на одном WS-соединении.
///
/// 1. Подписка — пакетами по `OBU_SUB_BATCH` потоков `ob.{pair}.400`, из
///    цикла чтения: снимки приходят, пока подписка ещё идёт.
/// 2. Первое сообщение потока — полный снимок (`full: true`) → книга.
/// 3. Дельты валидируются: `U == u_prev + 1`; пустая дельта двигает `u`.
/// 4. На разрыв — `unsubscribe` + `subscribe` этого потока: Gate отвечает
///    новым полным снимком, REST не нужен.
/// 5. На initial sync эмитим top-400, каждая дельта — `OrderBook` с
///    пришедшими уровнями (qty=0 — удаление).
/// 6. Повторный полный снимок (переподписка, реконнект) — diff против
///    прежней книги.
/// 7. Обрыв соединения — `BookEvent::Stale` всех книг, разрыв — `Stale`
///    символа. Следующий `Book` символа — книга снова сшита (полный снимок
///    переподписки).
pub async fn stream_orderbook_events_batch(
    _config: &ExchangeConfig,
    symbols: &[Symbol],
) -> Result<BoxStream<BookEvent>> {
    if symbols.is_empty() {
        return Ok(Box::pin(futures::stream::empty()));
    }

    let streams: Vec<String> = symbols
        .iter()
        .map(|s| obu_stream(&unified_to_gate(s), TOP_LEVELS))
        .collect();
    let (raw, resub_tx) = subscribe_obu(streams).await?;
    let (out_tx, out_rx) = mpsc::channel::<BookEvent>(8192);
    tokio::spawn(maintain_obu(raw, out_tx, resub_tx));

    Ok(Box::pin(ReceiverStream::new(out_rx)))
}

/// Сырой поток `spot.obu` и канал переподписки отдельных потоков: шард шлёт
/// туда имя потока, у которого разошлись `U/u`.
///
/// Подписка (на старте и после реконнекта) идёт пакетами из цикла чтения, а
/// не до него: без чтения входящих снимков (до 18 КБ на поток) Gate рвёт
/// соединение посреди подписки. Переподписки ждут конца первичной подписки:
/// отписка ещё не подписанного потока и его пакет дали бы дубль.
///
/// Сообщения `update` идут как `WsFrame::Data`; на каждом обрыве, перед
/// реконнектом, — одна отметка `WsFrame::Disconnected`.
async fn subscribe_obu(
    streams: Vec<String>,
) -> Result<(
    BoxStream<WsFrame<serde_json::Value>>,
    mpsc::UnboundedSender<String>,
)> {
    let (ws_stream, _) = connect_timeout(connect_async(WS_URL))
        .await
        .map_err(|e| GatewayError::WebSocket {
            exchange: EXCHANGE,
            message: e.to_string(),
        })?;

    let (resub_tx, mut resub_rx) = mpsc::unbounded_channel::<String>();
    let (tx, rx) = mpsc::channel::<WsFrame<serde_json::Value>>(2048);

    tokio::spawn(async move {
        let mut streams = streams;
        let (mut write, mut read) = ws_stream.split();
        let mut backoff = Duration::from_secs(1);
        let mut idle = ReadIdle::new(WS_READ_IDLE_TIMEOUT);

        'outer: loop {
            let mut pending: VecDeque<Vec<String>> = streams
                .chunks(OBU_SUB_BATCH)
                .map(|chunk| chunk.to_vec())
                .collect();
            let mut sub_pace = tokio::time::interval(OBU_SUB_PACE);
            let _ = write.send(Message::text(make_ping())).await;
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
                        if write.send(Message::text(make_ping())).await.is_err() {
                            break;
                        }
                    }
                    _ = sub_pace.tick(), if !pending.is_empty() => {
                        let Some(batch) = pending.pop_front() else {
                            continue;
                        };
                        let payload = batch.into_iter().map(serde_json::Value::String).collect();
                        if write
                            .send(Message::text(make_sub(OBU_CHANNEL, payload)))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(stream) = resub_rx.recv(), if pending.is_empty() => {
                        let mut batch = vec![stream];
                        while batch.len() < OBU_SUB_BATCH {
                            match resub_rx.try_recv() {
                                Ok(stream) => batch.push(stream),
                                Err(_) => break,
                            }
                        }
                        let payload: Vec<serde_json::Value> =
                            batch.into_iter().map(serde_json::Value::String).collect();
                        if write
                            .send(Message::text(make_unsub(OBU_CHANNEL, payload.clone())))
                            .await
                            .is_err()
                            || write
                                .send(Message::text(make_sub(OBU_CHANNEL, payload)))
                                .await
                                .is_err()
                        {
                            break;
                        }
                    }
                    msg = read.next() => {
                        idle.touch();
                        match msg {
                            Some(Ok(Message::Text(text))) => {
                                let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
                                    continue;
                                };
                                if json.get("channel").and_then(|v| v.as_str()) == Some("spot.pong") {
                                    continue;
                                }
                                let event = json.get("event").and_then(|v| v.as_str()).unwrap_or("");
                                if event == "subscribe" || event == "unsubscribe" {
                                    if json.get("error").is_none() {
                                        continue;
                                    }
                                    match unknown_pair_rejection(&json) {
                                        Some(rejected) if event == "subscribe" => {
                                            warn!(
                                                stream = %rejected.unknown,
                                                retry = rejected.rest.len(),
                                                "Gate obu: unknown pair rejected the whole subscribe batch, retrying without it"
                                            );
                                            streams.retain(|s| *s != rejected.unknown);
                                            if !rejected.rest.is_empty() {
                                                pending.push_back(rejected.rest);
                                            }
                                        }
                                        _ => warn!(event, "Gate obu request failed: {}", text),
                                    }
                                    continue;
                                }
                                if event == "update"
                                    && json.get("result").is_some()
                                    && tx.send(WsFrame::Data(json)).await.is_err()
                                {
                                    break 'outer;
                                }
                            }
                            Some(Ok(Message::Ping(data))) => {
                                let _ = write.send(Message::Pong(data)).await;
                            }
                            Some(Ok(Message::Close(_))) => {
                                warn!("Gate obu WS connection closed");
                                break;
                            }
                            Some(Err(e)) => {
                                warn!("Gate obu WS error: {}", e);
                                break;
                            }
                            None => {
                                warn!("Gate obu WS stream ended unexpectedly");
                                break;
                            }
                            _ => {}
                        }
                    }
                    _ = idle.expired() => {
                        warn!(
                            streams = streams.len(),
                            idle_secs = idle.timeout().as_secs(),
                            "Gate obu WS: no frames, connection presumed dead — reconnecting"
                        );
                        break;
                    }
                }
            }

            // Отметка обрыва — после всех принятых кадров: шард объявит свои
            // книги несшитыми до полных снимков переподписки.
            if tx.send(WsFrame::Disconnected).await.is_err() {
                break 'outer;
            }

            // Реконнект; подписка всех потоков — в начале витка 'outer.
            loop {
                if tx.is_closed() {
                    break 'outer;
                }
                warn!("Gate obu WS reconnecting in {backoff:?}…");
                tokio::time::sleep(backoff).await;
                match connect_timeout(connect_async(WS_URL)).await {
                    Ok((ws, _)) => {
                        (write, read) = ws.split();
                        backoff = Duration::from_secs(1);
                        info!("Gate obu WS reconnected");
                        break;
                    }
                    Err(e) => {
                        warn!("Gate obu WS reconnect failed: {}", e);
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                }
            }
        }
        debug!("Gate obu WS stream ended");
    });

    Ok((Box::pin(ReceiverStream::new(rx)), resub_tx))
}

/// Пакет подписки, отклонённый из-за неизвестной пары.
#[derive(Debug, PartialEq)]
struct RejectedBatch {
    /// Поток неизвестной пары — больше не подписываем.
    unknown: String,
    /// Остальные потоки пакета — подписать повторно.
    rest: Vec<String>,
}

/// Gate отклоняет пакет подписки целиком, если в нём есть неизвестная пара
/// (`unknown currency pair: X`, проверено вживую 16.12.2026): без повтора
/// молчали бы все остальные потоки пакета. Отказ эхом несёт `payload`
/// запроса — из него берём остальные потоки.
fn unknown_pair_rejection(ack: &serde_json::Value) -> Option<RejectedBatch> {
    let message = ack.get("error")?.get("message")?.as_str()?;
    let pair = message.strip_prefix(UNKNOWN_PAIR_ERROR)?.trim();
    let unknown = obu_stream(pair, TOP_LEVELS);
    let rest = ack
        .get("payload")?
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str())
        .filter(|s| *s != unknown)
        .map(String::from)
        .collect();
    Some(RejectedBatch { unknown, rest })
}

/// Stream real-time trades for multiple symbols over a single WebSocket.
pub async fn stream_trades_batch(
    _config: &ExchangeConfig,
    symbols: &[Symbol],
) -> Result<BoxStream<Trade>> {
    if symbols.is_empty() {
        return Ok(Box::pin(futures::stream::empty()));
    }

    let (ws_stream, _) = connect_timeout(connect_async(WS_URL))
        .await
        .map_err(|e| GatewayError::WebSocket {
            exchange: EXCHANGE,
            message: e.to_string(),
        })?;

    let (mut write, read) = ws_stream.split();

    // Subscribe to all symbols
    for sym in symbols {
        let pair = unified_to_gate(sym);
        let sub = make_sub("spot.trades", vec![serde_json::Value::String(pair)]);
        write
            .send(Message::text(sub))
            .await
            .map_err(|e| GatewayError::WebSocket {
                exchange: EXCHANGE,
                message: e.to_string(),
            })?;
    }

    let symbols_owned: Vec<Symbol> = symbols.to_vec();
    let (tx, rx) = mpsc::channel::<serde_json::Value>(1024);

    tokio::spawn(async move {
        let mut write = write;
        let mut read = read;
        let mut backoff = Duration::from_secs(1);
        let mut idle = ReadIdle::new(WS_READ_IDLE_TIMEOUT);

        'outer: loop {
            let _ = write.send(Message::text(make_ping())).await;
            let mut ping_interval = tokio::time::interval(Duration::from_secs(20));
            ping_interval.tick().await;
            idle.touch();

            loop {
                tokio::select! {
                    biased;
                    // Потребитель бросил стрим — закрываем соединение сразу.
                    _ = tx.closed() => break 'outer,
                    _ = ping_interval.tick() => {
                        if write.send(Message::text(make_ping())).await.is_err() {
                            break;
                        }
                    }
                    msg = read.next() => {
                        idle.touch();
                        match msg {
                            Some(Ok(Message::Text(text))) => {
                                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                                    if json.get("channel").and_then(|v| v.as_str()) == Some("spot.pong") {
                                        continue;
                                    }
                                    let event = json.get("event").and_then(|v| v.as_str()).unwrap_or("");
                                    if event == "subscribe" || event == "unsubscribe" {
                                        continue;
                                    }
                                    if event == "update" && json.get("result").is_some() {
                                        if tx.send(json).await.is_err() {
                                            break 'outer;
                                        }
                                    }
                                }
                            }
                            Some(Ok(Message::Ping(data))) => {
                                let _ = write.send(Message::Pong(data)).await;
                            }
                            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                            _ => {}
                        }
                    }
                    _ = idle.expired() => {
                        warn!(
                            idle_secs = idle.timeout().as_secs(),
                            "Gate WS: no frames, connection presumed dead — reconnecting"
                        );
                        break;
                    }
                }
            }

            // Reconnect
            loop {
                if tx.is_closed() {
                    break 'outer;
                }
                warn!("Gate WS trades batch reconnecting in {backoff:?}…");
                tokio::time::sleep(backoff).await;
                match connect_timeout(connect_async(WS_URL)).await {
                    Ok((ws, _)) => {
                        let (mut new_write, new_read) = ws.split();
                        let mut ok = true;
                        for sym in &symbols_owned {
                            let pair = unified_to_gate(sym);
                            let sub = make_sub(
                                "spot.trades",
                                vec![serde_json::Value::String(pair)],
                            );
                            if new_write.send(Message::text(sub)).await.is_err() {
                                ok = false;
                                break;
                            }
                        }
                        if !ok {
                            warn!("Gate WS trades batch subscribe failed after reconnect");
                            backoff = (backoff * 2).min(Duration::from_secs(30));
                            continue;
                        }
                        write = new_write;
                        read = new_read;
                        backoff = Duration::from_secs(1);
                        info!("Gate WS trades batch reconnected");
                        break;
                    }
                    Err(e) => {
                        warn!("Gate WS trades batch reconnect failed: {}", e);
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                }
            }
        }
        debug!("Gate WS trades batch stream ended");
    });

    Ok(Box::pin(ReceiverStream::new(rx).filter_map(|json| async move {
        let result = json.get("result")?;
        let raw: GateWsTradeResult = serde_json::from_value(result.clone()).ok()?;
        Some(raw.into_trade())
    })))
}

// ---------------------------------------------------------------------------
// Maintain logic (spot.obu)
// ---------------------------------------------------------------------------

struct SymbolState {
    book: LocalOrderBook,
    /// `u` последнего применённого сообщения (и пустой дельты).
    last_u: u64,
    /// Переподписка на разрыве `U/u` ждёт полный снимок.
    resub: Option<PendingResub>,
    resync_count: u32,
}

/// Отправленная переподписка потока: когда ушла и через сколько повторить.
struct PendingResub {
    sent_at: Instant,
    retry_after: Duration,
}

impl SymbolState {
    fn new() -> Self {
        Self {
            book: LocalOrderBook::with_max_per_side(TOP_LEVELS),
            last_u: 0,
            resub: None,
            resync_count: 0,
        }
    }
}

/// Книга потока разошлась с биржей (разрыв `U/u` или дельта до снимка):
/// просим у Gate новый полный снимок переподпиской одного потока.
fn request_resub(
    state: &mut SymbolState,
    stream: &str,
    resub_tx: &mpsc::UnboundedSender<String>,
    now: Instant,
) {
    if state.resub.is_some() {
        return;
    }
    let _ = resub_tx.send(stream.to_string());
    state.resub = Some(PendingResub {
        sent_at: now,
        retry_after: RESUB_SNAPSHOT_TIMEOUT,
    });
}

/// Повторяет переподписку потокам, которые так и не получили снимок.
fn retry_stale_resubs(
    states: &mut HashMap<Symbol, SymbolState>,
    resub_tx: &mpsc::UnboundedSender<String>,
    now: Instant,
) {
    for (symbol, state) in states.iter_mut() {
        let Some(pending) = state.resub.as_mut() else {
            continue;
        };
        if now.saturating_duration_since(pending.sent_at) < pending.retry_after {
            continue;
        }
        warn!(
            symbol = %symbol,
            waited_secs = pending.retry_after.as_secs(),
            "Gate Spot: no snapshot after resubscribe, resubscribing again"
        );
        let _ = resub_tx.send(obu_stream(&unified_to_gate(symbol), TOP_LEVELS));
        pending.sent_at = now;
        pending.retry_after = (pending.retry_after * 2).min(RESUB_BACKOFF_MAX);
    }
}

async fn maintain_obu(
    mut raw: BoxStream<WsFrame<serde_json::Value>>,
    out_tx: mpsc::Sender<BookEvent>,
    resub_tx: mpsc::UnboundedSender<String>,
) {
    let mut states: HashMap<Symbol, SymbolState> = HashMap::new();
    let mut resub_check = tokio::time::interval(RESUB_CHECK_INTERVAL);
    resub_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            // Выход закрыт (потребитель бросил стрим) — шард выходит и
            // дропает `raw`, сырой WS-таск закрывает соединение.
            _ = out_tx.closed() => {
                debug!("Gate Spot maintain shard: consumer dropped");
                return;
            }

            ev = raw.next() => {
                let Some(frame) = ev else {
                    debug!("Gate Spot maintain shard: ws stream ended");
                    return;
                };
                match frame {
                    WsFrame::Data(json) => {
                        let now = Instant::now();
                        if let Err(e) = handle_ws_event(&json, &mut states, &out_tx, &resub_tx, now).await {
                            debug!(error = %e, "gate spot obu event ignored");
                        }
                    }
                    WsFrame::Disconnected => send_disconnected(&states, &out_tx).await,
                }
            }

            _ = resub_check.tick() => {
                retry_stale_resubs(&mut states, &resub_tx, Instant::now());
            }
        }
    }
}

/// Соединение оборвалось: книги с этого момента могут расходиться с биржей.
/// Состояние не трогаем — подписка после реконнекта пришлёт полные снимки, и
/// книги сбросятся на них.
async fn send_disconnected(
    states: &HashMap<Symbol, SymbolState>,
    out_tx: &mpsc::Sender<BookEvent>,
) {
    if states.is_empty() {
        return;
    }
    let _ = out_tx
        .send(BookEvent::Stale {
            exchange: EXCHANGE,
            symbols: states.keys().cloned().collect(),
            reason: StaleReason::Disconnected,
        })
        .await;
}

async fn handle_ws_event(
    json: &serde_json::Value,
    states: &mut HashMap<Symbol, SymbolState>,
    out_tx: &mpsc::Sender<BookEvent>,
    resub_tx: &mpsc::UnboundedSender<String>,
    now: Instant,
) -> std::result::Result<(), &'static str> {
    let result = json.get("result").ok_or("no result")?;
    let raw: GateWsObuResult = serde_json::from_value(result.clone()).map_err(|_| "parse obu")?;
    let symbol = raw.symbol().ok_or("bad stream name")?;

    let bids = parse_levels(&raw.b);
    let asks = parse_levels(&raw.a);
    let event_time = raw.t.unwrap_or(0);

    let state = states
        .entry(symbol.clone())
        .or_insert_with(SymbolState::new);

    if raw.is_full() {
        let mut new_book = LocalOrderBook::with_max_per_side(TOP_LEVELS);
        new_book.set_snapshot(
            bids.iter().map(|l| (l.price, l.qty)),
            asks.iter().map(|l| (l.price, l.qty)),
            raw.u,
        );

        let prev_book = std::mem::take(&mut state.book);
        state.book = new_book;
        state.last_u = raw.u;
        if state.resub.take().is_some() {
            state.resync_count = 0;
        }

        info!(
            symbol = %symbol,
            levels_bids = state.book.bids.len(),
            levels_asks = state.book.asks.len(),
            u = raw.u,
            was_resync = prev_book.last_update_id > 0,
            "Gate Spot: local book initialized"
        );

        let ob = if prev_book.last_update_id > 0 {
            let (b, a) = state.book.diff_against_prev(&prev_book, TOP_LEVELS);
            OrderBook {
                exchange: EXCHANGE,
                symbol,
                bids: b,
                asks: a,
                timestamp_ms: event_time,
                sequence: Some(raw.u),
            }
        } else {
            state
                .book
                .to_orderbook(EXCHANGE, symbol, event_time, TOP_LEVELS)
        };
        let _ = out_tx.send(BookEvent::Book(ob)).await;
        return Ok(());
    }

    // Книга не готова (ждём снимок после переподписки): дельты не копим —
    // снимок авторитетен, цепочка продолжается от его `u`.
    if !state.book.ready {
        request_resub(state, &raw.s, resub_tx, now);
        return Ok(());
    }

    if raw.u <= state.last_u {
        return Ok(());
    }

    if raw.first != Some(state.last_u + 1) {
        state.resync_count += 1;
        warn!(
            symbol = %symbol,
            local_u = state.last_u,
            event_U = ?raw.first,
            event_u = raw.u,
            resync_count = state.resync_count,
            "Gate Spot: sequence gap, resubscribing for a fresh snapshot"
        );
        state.book.ready = false;
        request_resub(state, &raw.s, resub_tx, now);
        // До снимка шард по символу молчит — книга потребителя не сшита.
        let _ = out_tx
            .send(BookEvent::Stale {
                exchange: EXCHANGE,
                symbols: vec![symbol],
                reason: StaleReason::SequenceGap,
            })
            .await;
        return Ok(());
    }

    state.book.apply_diff(
        bids.iter().map(|l| (l.price, l.qty)),
        asks.iter().map(|l| (l.price, l.qty)),
        raw.u,
    );
    state.last_u = raw.u;

    // Пустая дельта только двигает `u` — эмитить нечего.
    if bids.is_empty() && asks.is_empty() {
        return Ok(());
    }

    let ob = OrderBook {
        exchange: EXCHANGE,
        symbol,
        bids,
        asks,
        timestamp_ms: event_time,
        sequence: Some(raw.u),
    };
    let _ = out_tx.send(BookEvent::Book(ob)).await;
    Ok(())
}

#[cfg(test)]
mod gap_tests {
    use super::*;
    use rust_decimal_macros::dec;
    use serde_json::json;

    const PAIR: &str = "CL3L_USDT";
    const U0: u64 = 46_483_600;

    fn stream() -> String {
        obu_stream(PAIR, TOP_LEVELS)
    }

    fn full(u: u64, asks: &[(&str, &str)]) -> serde_json::Value {
        let levels: Vec<serde_json::Value> = asks.iter().map(|(p, q)| json!([p, q])).collect();
        json!({
            "channel": "spot.obu",
            "event": "update",
            "result": {
                "t": 1797420784185u64,
                "full": true,
                "s": stream(),
                "u": u,
                "b": [["4.70", "100"]],
                "a": levels
            }
        })
    }

    fn delta(first: u64, u: u64, asks: &[(&str, &str)]) -> serde_json::Value {
        let levels: Vec<serde_json::Value> = asks.iter().map(|(p, q)| json!([p, q])).collect();
        json!({
            "channel": "spot.obu",
            "event": "update",
            "result": {"t": 1797420784288u64, "s": stream(), "u": u, "U": first, "a": levels}
        })
    }

    fn empty(first: u64, u: u64) -> serde_json::Value {
        json!({
            "channel": "spot.obu",
            "event": "update",
            "result": {"t": 1797420789535u64, "s": stream(), "u": u, "U": first}
        })
    }

    struct Harness {
        states: HashMap<Symbol, SymbolState>,
        out_tx: mpsc::Sender<BookEvent>,
        out_rx: mpsc::Receiver<BookEvent>,
        resub_tx: mpsc::UnboundedSender<String>,
        resub_rx: mpsc::UnboundedReceiver<String>,
        now: Instant,
        /// Принятое из `out_rx`, ещё не забранное `emitted`/`stale`.
        books: Vec<OrderBook>,
        stales: Vec<(Vec<Symbol>, StaleReason)>,
    }

    impl Harness {
        fn new() -> Self {
            let (out_tx, out_rx) = mpsc::channel(64);
            let (resub_tx, resub_rx) = mpsc::unbounded_channel();
            Self {
                states: HashMap::new(),
                out_tx,
                out_rx,
                resub_tx,
                resub_rx,
                now: Instant::now(),
                books: Vec::new(),
                stales: Vec::new(),
            }
        }

        fn drain(&mut self) {
            while let Ok(event) = self.out_rx.try_recv() {
                match event {
                    BookEvent::Book(book) => self.books.push(book),
                    BookEvent::Stale {
                        symbols, reason, ..
                    } => self.stales.push((symbols, reason)),
                    BookEvent::Purge(_) => panic!("Gate не снимает книги purge"),
                }
            }
        }

        async fn feed(&mut self, ev: serde_json::Value) {
            handle_ws_event(
                &ev,
                &mut self.states,
                &self.out_tx,
                &self.resub_tx,
                self.now,
            )
            .await
            .expect("obu event parses");
        }

        fn emitted(&mut self) -> Vec<OrderBook> {
            self.drain();
            std::mem::take(&mut self.books)
        }

        fn stale(&mut self) -> Vec<(Vec<Symbol>, StaleReason)> {
            self.drain();
            std::mem::take(&mut self.stales)
        }

        fn resubs(&mut self) -> Vec<String> {
            std::iter::from_fn(|| self.resub_rx.try_recv().ok()).collect()
        }

        fn state(&self) -> &SymbolState {
            self.states
                .get(&gate_pair_to_unified(PAIR))
                .expect("symbol state exists")
        }
    }

    /// Полный снимок эмитится всей книгой, сшитая дельта — пришедшими
    /// уровнями с `sequence = u`.
    #[tokio::test]
    async fn full_then_contiguous_delta_emits() {
        let mut h = Harness::new();
        h.feed(full(U0, &[("4.77", "12827"), ("4.78", "5")])).await;
        let snap = h.emitted();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].bids.len(), 1);
        assert_eq!(snap[0].asks.len(), 2);
        assert_eq!(snap[0].sequence, Some(U0));

        h.feed(delta(U0 + 1, U0 + 3, &[("4.78", "0")])).await;
        let live = h.emitted();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].asks.len(), 1);
        assert_eq!(live[0].asks[0].price, dec!(4.78));
        assert!(live[0].asks[0].qty.is_zero());
        assert_eq!(live[0].sequence, Some(U0 + 3));
        assert!(h.resubs().is_empty());
        assert_eq!(h.state().book.asks.len(), 1);
    }

    /// Регрессия: разрыв `U != u_prev + 1` просит снимок переподпиской
    /// одного потока (без REST) и до снимка ничего не эмитит.
    #[tokio::test]
    async fn regression_gap_resubscribes_over_ws() {
        let mut h = Harness::new();
        h.feed(full(U0, &[("4.77", "12827")])).await;
        h.emitted();

        h.feed(delta(U0 + 5, U0 + 6, &[("4.78", "11")])).await;
        assert!(h.emitted().is_empty(), "после разрыва книга не эмитится");
        assert_eq!(
            h.stale(),
            vec![(vec![gate_pair_to_unified(PAIR)], StaleReason::SequenceGap)],
            "книга объявлена несшитой"
        );
        assert_eq!(h.resubs(), vec![stream()]);
        assert!(!h.state().book.ready);

        h.feed(delta(U0 + 7, U0 + 8, &[("4.78", "12")])).await;
        assert!(h.emitted().is_empty());
        assert!(h.stale().is_empty(), "одна отметка на разрыв");
        assert!(
            h.resubs().is_empty(),
            "одна переподписка на поток, пока ждём снимок"
        );
    }

    /// Обрыв соединения: всё принятое до него отдано, затем `Stale` всех
    /// книг.
    #[tokio::test]
    async fn disconnect_marks_all_shard_books_stale() {
        let frames: BoxStream<WsFrame<serde_json::Value>> = Box::pin(futures::stream::iter([
            WsFrame::Data(full(U0, &[("4.77", "264")])),
            WsFrame::Disconnected,
        ]));
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);
        let (resub_tx, _resub_rx) = mpsc::unbounded_channel();
        // Сырой стрим кончился — шард выходит сам.
        maintain_obu(frames, out_tx, resub_tx).await;
        assert!(matches!(out_rx.recv().await, Some(BookEvent::Book(_))));
        match out_rx.recv().await {
            Some(BookEvent::Stale {
                symbols, reason, ..
            }) => {
                assert_eq!(symbols, vec![gate_pair_to_unified(PAIR)]);
                assert_eq!(reason, StaleReason::Disconnected);
            }
            other => panic!("ждали Stale, пришло {other:?}"),
        }
        assert!(out_rx.recv().await.is_none());
    }

    /// Регрессия: повторный полный снимок после разрыва эмитит diff против
    /// прежней книги (пропавший уровень — qty=0), и цепочка идёт от его `u`.
    #[tokio::test]
    async fn regression_repeated_full_emits_diff_and_continues_chain() {
        let mut h = Harness::new();
        h.feed(full(U0, &[("4.77", "12827"), ("4.79", "3")])).await;
        h.feed(delta(U0 + 5, U0 + 6, &[("4.78", "11")])).await;
        h.emitted();
        h.resubs();

        let u2 = U0 + 16;
        h.feed(full(u2, &[("4.77", "264")])).await;
        let diff = h.emitted();
        assert_eq!(diff.len(), 1);
        let has = |p, q| diff[0].asks.iter().any(|l| l.price == p && l.qty == q);
        assert!(has(dec!(4.77), dec!(264)));
        assert!(has(dec!(4.79), dec!(0)), "пропавший уровень — qty=0");
        assert!(diff[0].bids.is_empty(), "неизменный bid в diff не попадает");
        assert!(h.state().book.ready);
        assert!(h.state().resub.is_none());

        h.feed(delta(u2 + 1, u2 + 1, &[("4.77", "300")])).await;
        let live = h.emitted();
        assert_eq!(live.len(), 1, "дельта после снимка эмитится");
        assert_eq!(live[0].sequence, Some(u2 + 1));
    }

    /// Регрессия: пустая дельта (`U/u` без `b`/`a`, у тонких книг 71%
    /// сообщений) двигает `u` без эмита — иначе следующая дельта считалась
    /// бы разрывом.
    #[tokio::test]
    async fn regression_empty_delta_moves_u_without_emit() {
        let mut h = Harness::new();
        h.feed(full(U0, &[("4.77", "264")])).await;
        h.emitted();

        h.feed(empty(U0 + 1, U0 + 4)).await;
        assert!(h.emitted().is_empty());
        assert_eq!(h.state().last_u, U0 + 4);

        h.feed(delta(U0 + 5, U0 + 5, &[("4.77", "1")])).await;
        assert_eq!(h.emitted().len(), 1);
        assert!(h.resubs().is_empty(), "после пустой дельты разрыва нет");
    }

    /// Потерянная переподписка повторяется с удвоением ожидания, а снимок
    /// снимает ожидание.
    #[tokio::test]
    async fn stale_resubscribe_is_retried_with_backoff() {
        let mut h = Harness::new();
        let t0 = h.now;
        h.feed(full(U0, &[("4.77", "264")])).await;
        h.feed(delta(U0 + 5, U0 + 6, &[("4.78", "11")])).await;
        assert_eq!(h.resubs().len(), 1);

        retry_stale_resubs(&mut h.states, &h.resub_tx, t0 + Duration::from_secs(5));
        assert!(h.resubs().is_empty());
        retry_stale_resubs(&mut h.states, &h.resub_tx, t0 + RESUB_SNAPSHOT_TIMEOUT);
        assert_eq!(h.resubs(), vec![stream()]);
        retry_stale_resubs(&mut h.states, &h.resub_tx, t0 + Duration::from_secs(29));
        assert!(h.resubs().is_empty(), "второе ожидание вдвое длиннее");
        retry_stale_resubs(&mut h.states, &h.resub_tx, t0 + Duration::from_secs(30));
        assert_eq!(h.resubs().len(), 1);

        h.feed(full(U0 + 40, &[("4.77", "264")])).await;
        retry_stale_resubs(&mut h.states, &h.resub_tx, t0 + Duration::from_secs(300));
        assert!(h.resubs().is_empty(), "снимок снял ожидание");
    }

    /// Регрессия: Gate отклоняет пакет подписки целиком из-за одной
    /// неизвестной пары (вживую 16.12.2026) — остальные потоки пакета
    /// подписываются повторно, неизвестная пара выбывает.
    #[test]
    fn regression_unknown_pair_rejection_retries_rest_of_batch() {
        let ack = json!({
            "time": 1797420867u64,
            "channel": "spot.obu",
            "event": "subscribe",
            "payload": ["ob.BTC_USDT.400", "ob.NOTAPAIR_USDT.400", "ob.ETH_USDT.400"],
            "error": {"code": 2, "message": "unknown currency pair: NOTAPAIR_USDT"},
            "result": {"status": "fail"}
        });
        assert_eq!(
            unknown_pair_rejection(&ack),
            Some(RejectedBatch {
                unknown: "ob.NOTAPAIR_USDT.400".into(),
                rest: vec!["ob.BTC_USDT.400".into(), "ob.ETH_USDT.400".into()],
            })
        );

        let other = json!({
            "event": "subscribe",
            "payload": ["ob.BTC_USDT.100"],
            "error": {"code": 2, "message": "unsupported order book level: 100"}
        });
        assert_eq!(unknown_pair_rejection(&other), None);
    }
}
