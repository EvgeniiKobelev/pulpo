use crate::rate_limit::spot_limiter;
use crate::spot::mapper::*;
use crate::spot::rest::KucoinRest;
use futures::{SinkExt, StreamExt};
use gateway_core::*;
use rust_decimal::Decimal;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

const EXCHANGE: ExchangeId = ExchangeId::Kucoin;

/// Сколько уровней локальной книги на сторону держим и отдаём. Канал
/// `/market/level2` идёт по всей глубине (у BTC 45% изменений глубже
/// 100-го уровня): дальние уровни обрезаем, «дыры» глубже 1000 на top-100
/// не влияют.
const TOP_LEVELS: usize = 1000;

/// Буфер дельт символа, пока ждём REST-снимок. BTC шлёт ~437 сообщ./с —
/// 16384 хватает на ~37 с. При переполнении выбрасываем старейшие: снимок
/// снимается, когда запрос выходит из очереди лимитера, и сшивается со
/// свежими дельтами; не сшился (снимок старше буфера) — перезапрос.
const MAX_BUFFER: usize = 16384;
/// После стольких подряд неудачных bootstrap'ов считаем книгу безнадёжно
/// протухшей и эмитим purge (qty=0 по ранее отданным уровням), чтобы
/// downstream снял зомби до следующего успешного re-sync.
const PURGE_AFTER_FAILURES: u32 = 3;
/// Вес REST-снимка стакана в пуле Spot.
const SNAPSHOT_WEIGHT: u32 = 3;
/// Пауза перед повтором снимка, оказавшегося старше начала буфера: полный
/// стакан KuCoin отдаётся из кэша, который обновляется раз в ≈1–1,5 с
/// (проба 16.12.2026: один `sequence` снимка приходил до 4 раз подряд).
/// Дальше пауза удваивается до `STALE_SNAPSHOT_RETRY_MAX`.
const STALE_SNAPSHOT_RETRY: Duration = Duration::from_secs(1);
const STALE_SNAPSHOT_RETRY_MAX: Duration = Duration::from_secs(8);
/// Пауза перед снимками ресинка после переподключения WS: поток
/// `/market/level2` нового соединения начинается через ≈0,5 с после
/// `welcome` (проба K5 16.12.2026), а снимок из кэша REST старше его начала.
/// Запрошенный сразу, он ложился в пустой буфер, и первая дельта давала
/// `sequence gap`; с паузой буфер уже не пуст, и снимок проходит сшивкой
/// или веткой «снимок старше буфера».
const RESYNC_SNAPSHOT_DELAY: Duration = Duration::from_secs(1);
/// KuCoin принимает до 100 символов в одном топике.
const SYMBOLS_PER_TOPIC: usize = 100;

/// Monotonic counter for unique message IDs.
static MSG_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    MSG_ID.fetch_add(1, Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// WS helpers
// ---------------------------------------------------------------------------

/// Build a KuCoin WS subscription message.
fn make_sub(topic: &str) -> String {
    serde_json::json!({
        "id": next_id(),
        "type": "subscribe",
        "topic": topic,
        "response": true
    })
    .to_string()
}

/// Build a KuCoin WS ping message.
fn make_ping() -> String {
    serde_json::json!({
        "id": next_id(),
        "type": "ping"
    })
    .to_string()
}

/// Obtain a WS endpoint URL with token from the KuCoin bullet-public API.
async fn get_ws_url(config: &ExchangeConfig) -> Result<(String, u64)> {
    let rest = KucoinRest::new(config);
    let bullet = rest.bullet_public().await?;
    let server = bullet.instance_servers.into_iter().next().ok_or_else(|| {
        GatewayError::WebSocket {
            exchange: EXCHANGE,
            message: "no instance servers returned".into(),
        }
    })?;
    let ping_interval_ms = server.ping_interval.unwrap_or(18000);
    // KuCoin requires trailing slash in the path: wss://host/?token=...
    let endpoint = server.endpoint.to_string();
    let url = format!("{}?token={}", endpoint, bullet.token);
    Ok((url, ping_interval_ms))
}

// ---------------------------------------------------------------------------
// Core WS loop
// ---------------------------------------------------------------------------

/// Сообщения идут как `WsFrame::Data`; на каждом обрыве, перед реконнектом, —
/// одна отметка `WsFrame::Disconnected`.
async fn run_ws_loop(
    config: ExchangeConfig,
    topics: Vec<String>,
    tx: mpsc::Sender<WsFrame<KucoinWsMessage>>,
) {
    let mut backoff = Duration::from_secs(1);

    loop {
        if tx.is_closed() {
            break;
        }

        // Get a fresh token + endpoint for each (re)connection.
        let (ws_url, ping_interval_ms) = match get_ws_url(&config).await {
            Ok(v) => {
                backoff = Duration::from_secs(1);
                v
            }
            Err(e) => {
                warn!("KuCoin WS bullet-public failed: {e}, retrying in {backoff:?}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
                continue;
            }
        };

        let ws = match connect_timeout(connect_async(&ws_url)).await {
            Ok((ws, _)) => {
                info!("KuCoin WS connected");
                ws
            }
            Err(e) => {
                warn!("KuCoin WS connect failed: {e}, retrying in {backoff:?}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
                continue;
            }
        };

        let (mut write, mut read) = ws.split();

        // Subscribe to all topics.
        let mut sub_ok = true;
        for topic in &topics {
            if write.send(Message::text(make_sub(topic))).await.is_err() {
                warn!("KuCoin WS subscribe failed for {topic}");
                sub_ok = false;
                break;
            }
        }
        if !sub_ok {
            backoff = (backoff * 2).min(Duration::from_secs(30));
            continue;
        }

        // Ping interval — KuCoin default is 18s, timeout is 10s.
        // Сверху 20 с: pingInterval сервера не должен обогнать дедлайн
        // тишины WS_READ_IDLE_TIMEOUT — иначе живое тихое соединение рвётся.
        let ping_secs = (ping_interval_ms / 1000).clamp(5, 20);
        let mut ping_timer = tokio::time::interval(Duration::from_secs(ping_secs));
        ping_timer.tick().await; // skip first immediate tick
        let mut idle = ReadIdle::new(WS_READ_IDLE_TIMEOUT);

        backoff = Duration::from_secs(1);

        // ---- message loop ----
        loop {
            tokio::select! {
                biased;
                // Потребитель бросил стрим — закрываем соединение сразу.
                _ = tx.closed() => {
                    debug!("WS receiver dropped");
                    return;
                }
                _ = ping_timer.tick() => {
                    if write.send(Message::text(make_ping())).await.is_err() {
                        warn!("KuCoin WS ping failed");
                        break;
                    }
                }
                msg = read.next() => {
                    idle.touch();
                    match msg {
                        Some(Ok(Message::Text(text))) => {
                            if let Ok(ws_msg) = serde_json::from_str::<KucoinWsMessage>(&text) {
                                // Отказ подписки (`topic … is invalid`) — весь
                                // топик без данных: без лога это не видно.
                                if ws_msg.msg_type == "error" {
                                    warn!("KuCoin WS request rejected: {}", text);
                                    continue;
                                }
                                // Skip pong и ack. `welcome` приходит на каждое
                                // (пере)подключение: шард стакана по нему
                                // пересинхронизирует книги, у остальных
                                // стримов в нём нет `data`.
                                if ws_msg.msg_type != "message" && ws_msg.msg_type != "welcome" {
                                    continue;
                                }
                                if tx.send(WsFrame::Data(ws_msg)).await.is_err() {
                                    debug!("KuCoin WS receiver dropped");
                                    return;
                                }
                            }
                        }
                        Some(Ok(Message::Ping(data))) => {
                            let _ = write.send(Message::Pong(data)).await;
                        }
                        Some(Ok(Message::Close(_))) => {
                            warn!("KuCoin WS closed by server");
                            break;
                        }
                        Some(Err(e)) => {
                            warn!("KuCoin WS error: {e}");
                            break;
                        }
                        None => {
                            warn!("KuCoin WS stream ended");
                            break;
                        }
                        _ => {}
                    }
                }
                _ = idle.expired() => {
                    warn!(
                        idle_secs = idle.timeout().as_secs(),
                        "KuCoin WS: no frames, connection presumed dead — reconnecting"
                    );
                    break;
                }
            }
        }

        // Отметка обрыва — после всех принятых сообщений: шард объявит свои
        // книги несшитыми до ресинка по `welcome` нового соединения.
        if tx.send(WsFrame::Disconnected).await.is_err() {
            break;
        }
        if tx.is_closed() {
            break;
        }
        warn!("KuCoin WS reconnecting in {backoff:?}");
        tokio::time::sleep(backoff).await;
    }
    debug!("KuCoin WS loop ended");
}

/// Spawn WS loop and return a receiver for parsed messages.
fn subscribe_and_stream(
    config: &ExchangeConfig,
    topics: Vec<String>,
) -> mpsc::Receiver<WsFrame<KucoinWsMessage>> {
    let (tx, rx) = mpsc::channel::<WsFrame<KucoinWsMessage>>(1024);
    let cfg = config.clone();
    tokio::spawn(async move {
        run_ws_loop(cfg, topics, tx).await;
    });
    rx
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
    config: &ExchangeConfig,
    symbol: &Symbol,
) -> Result<BoxStream<Trade>> {
    let pair = unified_to_kucoin(symbol);
    let topic = format!("/market/match:{pair}");
    let mut rx = subscribe_and_stream(config, vec![topic]);

    let (tx_out, rx_out) = mpsc::channel::<Trade>(256);
    tokio::spawn(async move {
        while let Some(frame) = recv_while_open(&mut rx, &tx_out).await {
            let WsFrame::Data(msg) = frame else {
                continue;
            };
            if let Some(data) = msg.data {
                if let Ok(trade_data) = serde_json::from_value::<KucoinWsTradeData>(data) {
                    let trade = trade_data.into_trade();
                    if tx_out.send(trade).await.is_err() {
                        return;
                    }
                }
            }
        }
    });

    Ok(Box::pin(ReceiverStream::new(rx_out)))
}

/// Stream kline/candlestick updates for a single symbol.
pub async fn stream_candles(
    config: &ExchangeConfig,
    symbol: &Symbol,
    interval: Interval,
) -> Result<BoxStream<Candle>> {
    let pair = unified_to_kucoin(symbol);
    let iv = interval_to_kucoin_ws(interval);
    let topic = format!("/market/candles:{pair}_{iv}");
    let mut rx = subscribe_and_stream(config, vec![topic]);

    let (tx_out, rx_out) = mpsc::channel::<Candle>(256);
    tokio::spawn(async move {
        while let Some(frame) = recv_while_open(&mut rx, &tx_out).await {
            let WsFrame::Data(msg) = frame else {
                continue;
            };
            if let Some(data) = msg.data {
                if let Ok(candle_data) = serde_json::from_value::<KucoinWsCandleData>(data) {
                    if let Some(candle) = candle_data.into_candle() {
                        if tx_out.send(candle).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });

    Ok(Box::pin(ReceiverStream::new(rx_out)))
}

// ---------------------------------------------------------------------------
// Batch (multi-symbol) streams
// ---------------------------------------------------------------------------

/// Топики `{prefix}:{пары}` по `SYMBOLS_PER_TOPIC` пар. Топик с невалидным
/// символом KuCoin отвергает целиком (`topic … is invalid`; вживую
/// 16.12.2026 одна `币安人生-USDT` глушила соседние пары топика), поэтому
/// пары с не-ASCII именем в топики не идут — один `warn!` на вызов.
fn batch_topics(prefix: &str, symbols: &[Symbol]) -> Vec<String> {
    let (pairs, skipped): (Vec<String>, Vec<String>) = symbols
        .iter()
        .map(unified_to_kucoin)
        .partition(|pair| pair.is_ascii());
    if !skipped.is_empty() {
        warn!(
            ?skipped,
            "KuCoin: pairs with non-ASCII names not subscribed — KuCoin rejects the whole topic"
        );
    }
    pairs
        .chunks(SYMBOLS_PER_TOPIC)
        .map(|chunk| format!("{prefix}:{}", chunk.join(",")))
        .collect()
}

/// Стрим консистентного стакана (до 1000 уровней на сторону) для множества
/// символов через `/market/level2` (дельты по всей глубине) на одном
/// WS-соединении, по образцу Binance spot:
///
/// 1. Дельты символа буферизуются до REST-снимка; снимки идут через
///    глобальный лимитер (`SNAPSHOT_WEIGHT` за снимок).
/// 2. Снимок с ключом — полный стакан, без ключа — публичный `level2_100`
///    (деградация глубины, см. `KucoinRest::full_orderbook`).
/// 3. Сшивка: сообщения с `sequenceEnd <= snapshot` отбрасываются, первое
///    применимое — `sequenceStart <= snapshot + 1`; внутри сообщения
///    применяются только изменения с `sequence` больше книжного.
/// 4. Дальше `sequenceStart == sequenceEnd прошлого + 1`; разрыв → новый
///    REST-снимок.
/// 5. На initial sync эмитим top-1000, каждая дельта — `OrderBook` с
///    пришедшими уровнями (qty=0 — удаление).
/// 6. Ресинк (разрыв, переподключение WS) эмитит diff против прежней книги.
/// 7. Обрыв соединения — `BookEvent::Stale` всех книг, разрыв — `Stale`
///    символа, purge — `BookEvent::Purge` (книга очищена, но не сшита).
///    Следующий `Book` символа — книга снова сшита (REST-ресинк).
pub async fn stream_orderbook_events_batch(
    config: &ExchangeConfig,
    symbols: &[Symbol],
) -> Result<BoxStream<BookEvent>> {
    if symbols.is_empty() {
        return Ok(Box::pin(futures::stream::empty()));
    }

    let topics = batch_topics("/market/level2", symbols);
    let rest = Arc::new(KucoinRest::new(config));
    if rest.has_credentials() {
        info!(
            symbols = symbols.len(),
            "KuCoin Spot level2: snapshots — full order book by API key"
        );
    } else {
        info!(
            symbols = symbols.len(),
            "KuCoin Spot level2: no API key — snapshots from public level2_100, depth beyond 100 levels is partial"
        );
    }
    let rx = subscribe_and_stream(config, topics);
    let (out_tx, out_rx) = mpsc::channel::<BookEvent>(8192);
    tokio::spawn(maintain_l2(rx, out_tx, rest));

    Ok(Box::pin(ReceiverStream::new(out_rx)))
}

/// Stream real-time trades for multiple symbols over a single WS connection.
///
/// KuCoin allows up to 100 symbols per topic, so we split into chunks.
pub async fn stream_trades_batch(
    config: &ExchangeConfig,
    symbols: &[Symbol],
) -> Result<BoxStream<Trade>> {
    if symbols.is_empty() {
        return Ok(Box::pin(futures::stream::empty()));
    }

    let topics = batch_topics("/market/match", symbols);
    let mut rx = subscribe_and_stream(config, topics);

    let (tx_out, rx_out) = mpsc::channel::<Trade>(256);
    tokio::spawn(async move {
        while let Some(frame) = recv_while_open(&mut rx, &tx_out).await {
            let WsFrame::Data(msg) = frame else {
                continue;
            };
            if let Some(data) = msg.data {
                if let Ok(trade_data) = serde_json::from_value::<KucoinWsTradeData>(data) {
                    let trade = trade_data.into_trade();
                    if tx_out.send(trade).await.is_err() {
                        return;
                    }
                }
            }
        }
    });

    Ok(Box::pin(ReceiverStream::new(rx_out)))
}

// ---------------------------------------------------------------------------
// Maintain logic (/market/level2)
// ---------------------------------------------------------------------------

/// Сообщение `/market/level2`, разобранное для книги и буфера до снимка.
struct L2Diff {
    sequence_start: u64,
    sequence_end: u64,
    time: u64,
    bids: Vec<L2Change>,
    asks: Vec<L2Change>,
}

impl L2Diff {
    fn from_update(update: &KucoinWsL2Update) -> Self {
        Self {
            sequence_start: update.sequence_start,
            sequence_end: update.sequence_end,
            time: update.time.unwrap_or(0),
            bids: parse_l2_changes(&update.changes.bids),
            asks: parse_l2_changes(&update.changes.asks),
        }
    }
}

/// Состояние одного символа в шарде.
struct SymbolState {
    book: LocalOrderBook,
    /// Сообщения, накопленные пока ждём REST-снимок.
    buffer: VecDeque<L2Diff>,
    /// REST-снимок для текущего цикла уже запрошен.
    bootstrap_in_flight: bool,
    resync_count: u32,
    /// Подряд проваленные bootstrap'ы с последнего успешного sync.
    failed_bootstraps: u32,
    /// Снимки старше начала буфера в текущем цикле бутстрапа (кэш REST) —
    /// не провалы, задают паузу повтора.
    stale_snapshots: u32,
}

impl SymbolState {
    fn new() -> Self {
        Self {
            book: LocalOrderBook::with_max_per_side(TOP_LEVELS),
            buffer: VecDeque::new(),
            bootstrap_in_flight: false,
            resync_count: 0,
            failed_bootstraps: 0,
            stale_snapshots: 0,
        }
    }
}

/// Пауза перед `n`-м подряд повтором снимка, старшего буфера: 1, 2, 4, 8 с.
fn stale_snapshot_delay(n: u32) -> Duration {
    let doublings = n.saturating_sub(1).min(3);
    (STALE_SNAPSHOT_RETRY * 2u32.pow(doublings)).min(STALE_SNAPSHOT_RETRY_MAX)
}

/// Запрос REST-снимка символа и пауза перед ним.
#[derive(Debug, PartialEq)]
struct SnapshotRequest {
    symbol: Symbol,
    delay: Duration,
}

/// Результат REST-снимка, доставленный шарду.
struct SnapshotMsg {
    symbol: Symbol,
    /// Поколение WS-соединения, в котором снимок запрошен.
    epoch: u64,
    sequence: u64,
    time: u64,
    bids: Vec<(Decimal, Decimal)>,
    asks: Vec<(Decimal, Decimal)>,
}

/// Итог применения сообщения к книге.
enum L2Apply {
    /// Сообщение целиком не новее книги.
    Stale,
    /// `sequenceStart` дальше `книга + 1` — сообщения пропущены.
    Gap,
    /// Применены изменения новее книги — только их и эмитим.
    Applied { bids: Vec<Level>, asks: Vec<Level> },
}

/// Применяет сообщение к книге. Изменения с `sequence` не больше книжного
/// уже в книге (снимок или перекрытое сообщение) — пропускаются; обе стороны
/// делят одну нумерацию, внутри стороны применяем по возрастанию `sequence`.
///
/// Изменение с ценой 0 не уровень: «If the price is 0, ignore the messages
/// and update the sequence» (дока KuCoin, Level-2 `/market/level2`,
/// Calibration procedure, шаг 5 — `github.com/Kucoin/kucoin-api-docs`,
/// `source/localizable/index.html.md`). В книгу его не кладём и не эмитим,
/// номер книги всё равно сдвигается до `sequenceEnd`.
fn apply_l2(book: &mut LocalOrderBook, diff: &L2Diff) -> L2Apply {
    let base = book.last_update_id;
    if diff.sequence_end <= base {
        return L2Apply::Stale;
    }
    if diff.sequence_start > base + 1 {
        return L2Apply::Gap;
    }
    let fresh = |changes: &[L2Change]| -> Vec<Level> {
        let mut fresh: Vec<&L2Change> = changes
            .iter()
            .filter(|c| c.sequence > base && !c.price.is_zero())
            .collect();
        fresh.sort_by_key(|c| c.sequence);
        fresh
            .into_iter()
            .map(|c| Level::new(c.price, c.size))
            .collect()
    };
    let bids = fresh(&diff.bids);
    let asks = fresh(&diff.asks);
    book.apply_diff(
        bids.iter().map(|l| (l.price, l.qty)),
        asks.iter().map(|l| (l.price, l.qty)),
        diff.sequence_end,
    );
    L2Apply::Applied { bids, asks }
}

/// Maintain loop одного WS-соединения: сообщения `/market/level2`, запросы
/// и результаты REST-снимков, эмит `BookEvent`.
async fn maintain_l2(
    mut rx: mpsc::Receiver<WsFrame<KucoinWsMessage>>,
    out_tx: mpsc::Sender<BookEvent>,
    source: Arc<dyn SnapshotSource>,
) {
    let mut states: HashMap<Symbol, SymbolState> = HashMap::new();
    // Ключ отвергнут на текущем WS-соединении — снимки публичные; сбрасывает
    // `welcome` (в том числе плановое переподключение раз в 24 ч).
    let key_rejected = Arc::new(AtomicBool::new(false));
    // Поколение WS-соединения: растёт на обрыве и на каждом `welcome`.
    // Снимок, запрошенный в прошлом поколении, не знает пропущенного за обрыв.
    let mut epoch: u64 = 0;
    let (snap_tx, mut snap_rx) = mpsc::channel::<SnapshotMsg>(256);
    let (boot_tx, mut boot_rx) = mpsc::unbounded_channel::<SnapshotRequest>();

    loop {
        // biased: снимки и запросы раньше потока дельт — BTC шлёт сотни
        // сообщений в секунду и иначе вытеснял бы применение снимков.
        tokio::select! {
            biased;
            // Выход закрыт (потребитель бросил стрим) — шард выходит и
            // дропает `rx`, WS-цикл закрывает соединение.
            _ = out_tx.closed() => {
                debug!("KuCoin Spot maintain shard: consumer dropped");
                return;
            }

            Some(snap) = snap_rx.recv() => {
                let symbol = snap.symbol.clone();
                if let Some(delay) = handle_snapshot(snap, &mut states, &out_tx, epoch).await {
                    spawn_bootstrap(
                        symbol,
                        source.clone(),
                        key_rejected.clone(),
                        epoch,
                        delay,
                        snap_tx.clone(),
                    );
                }
            }

            Some(request) = boot_rx.recv() => {
                spawn_bootstrap(
                    request.symbol,
                    source.clone(),
                    key_rejected.clone(),
                    epoch,
                    request.delay,
                    snap_tx.clone(),
                );
            }

            msg = rx.recv() => {
                let Some(frame) = msg else {
                    debug!("KuCoin Spot maintain shard: ws stream ended");
                    return;
                };
                let msg = match frame {
                    WsFrame::Data(msg) => msg,
                    WsFrame::Disconnected => {
                        handle_disconnect(&states, &out_tx, &mut epoch).await;
                        continue;
                    }
                };
                if msg.msg_type == "welcome" {
                    resync_all(&mut states, &boot_tx, &key_rejected, &mut epoch);
                    continue;
                }
                let Some(data) = msg.data else {
                    continue;
                };
                match serde_json::from_value::<KucoinWsL2Update>(data) {
                    Ok(update) => handle_l2_update(&update, &mut states, &out_tx, &boot_tx).await,
                    Err(e) => debug!(error = %e, "kucoin spot level2 message ignored"),
                }
            }
        }
    }
}

fn buffer_diff(state: &mut SymbolState, diff: L2Diff) {
    if state.buffer.len() >= MAX_BUFFER {
        state.buffer.pop_front();
    }
    state.buffer.push_back(diff);
}

fn request_snapshot(
    state: &mut SymbolState,
    symbol: &Symbol,
    delay: Duration,
    boot_tx: &mpsc::UnboundedSender<SnapshotRequest>,
) {
    if state.bootstrap_in_flight {
        return;
    }
    state.bootstrap_in_flight = true;
    let _ = boot_tx.send(SnapshotRequest {
        symbol: symbol.clone(),
        delay,
    });
}

/// WS оборвался: книги с этого момента могут расходиться с биржей, и
/// поколение соединения кончается. Снимок, запрошенный до обрыва, не знает
/// пропущенного за него — `handle_snapshot` отбросит его по поколению, даже
/// если он придёт раньше `welcome` нового соединения: иначе после `Stale`
/// пришёл бы `Book` несшитой книги, а `welcome` молча увёл бы её в ресинк.
/// Состояние книг не трогаем — в REST-ресинк их отправит `welcome`
/// (`resync_all`).
async fn handle_disconnect(
    states: &HashMap<Symbol, SymbolState>,
    out_tx: &mpsc::Sender<BookEvent>,
    epoch: &mut u64,
) {
    *epoch += 1;
    let symbols = states.keys().cloned().collect();
    send_stale(out_tx, EXCHANGE, symbols, StaleReason::Disconnected).await;
}

/// WS (пере)подключился: сообщения, пропущенные без связи, не придут, а
/// тихая книга может не прислать нового и через минуту — все книги
/// соединения пересинхронизируются REST-снимком через
/// `RESYNC_SNAPSHOT_DELAY`, когда поток нового соединения уже идёт (эмит —
/// diff против прежней книги). Перезапрос — и книгам с бутстрапом в полёте: снимок,
/// запрошенный до обрыва, отбросит `handle_snapshot` по поколению
/// соединения (оно выросло уже на обрыве, `handle_disconnect`, и здесь
/// растёт ещё на единицу). Отвергнутый на прошлом соединении ключ пробуем
/// снова.
fn resync_all(
    states: &mut HashMap<Symbol, SymbolState>,
    boot_tx: &mpsc::UnboundedSender<SnapshotRequest>,
    key_rejected: &AtomicBool,
    epoch: &mut u64,
) {
    *epoch += 1;
    key_rejected.store(false, Ordering::Relaxed);
    let mut resynced = 0usize;
    for (symbol, state) in states.iter_mut() {
        state.buffer.clear();
        if state.book.ready {
            state.book.ready = false;
            state.resync_count += 1;
            resynced += 1;
        }
        state.bootstrap_in_flight = false;
        state.stale_snapshots = 0;
        request_snapshot(state, symbol, RESYNC_SNAPSHOT_DELAY, boot_tx);
    }
    if resynced > 0 {
        info!(
            books = resynced,
            "KuCoin Spot level2: WS reconnected, re-syncing books from REST"
        );
    }
}

async fn handle_l2_update(
    update: &KucoinWsL2Update,
    states: &mut HashMap<Symbol, SymbolState>,
    out_tx: &mpsc::Sender<BookEvent>,
    boot_tx: &mpsc::UnboundedSender<SnapshotRequest>,
) {
    let symbol = kucoin_pair_to_unified(&update.symbol);
    let diff = L2Diff::from_update(update);
    let state = states
        .entry(symbol.clone())
        .or_insert_with(SymbolState::new);

    if !state.book.ready {
        buffer_diff(state, diff);
        request_snapshot(state, &symbol, Duration::ZERO, boot_tx);
        return;
    }

    match apply_l2(&mut state.book, &diff) {
        L2Apply::Stale => {}
        L2Apply::Gap => {
            state.resync_count += 1;
            warn!(
                symbol = %symbol,
                local_seq = state.book.last_update_id,
                event_start = diff.sequence_start,
                event_end = diff.sequence_end,
                resync_count = state.resync_count,
                "KuCoin Spot: sequence gap, triggering re-sync"
            );
            state.book.ready = false;
            state.buffer.clear();
            state.buffer.push_back(diff);
            request_snapshot(state, &symbol, Duration::ZERO, boot_tx);
            // До ресинка шард по символу молчит — книга потребителя не сшита.
            send_stale(out_tx, EXCHANGE, vec![symbol], StaleReason::SequenceGap).await;
        }
        L2Apply::Applied { bids, asks } => {
            if bids.is_empty() && asks.is_empty() {
                return;
            }
            let ob = OrderBook {
                exchange: EXCHANGE,
                symbol,
                bids,
                asks,
                timestamp_ms: diff.time,
                sequence: Some(diff.sequence_end),
            };
            let _ = out_tx.send(BookEvent::Book(ob)).await;
        }
    }
}

async fn handle_snapshot(
    snap: SnapshotMsg,
    states: &mut HashMap<Symbol, SymbolState>,
    out_tx: &mpsc::Sender<BookEvent>,
    epoch: u64,
) -> Option<Duration> {
    let Some(state) = states.get_mut(&snap.symbol) else {
        return None;
    };
    // Снимок прошлого соединения: пропущенного за обрыв в нём может не быть,
    // а дельты, с которыми его сшивать, остались в старом соединении. Новому
    // соединению свой снимок запросит (или уже запросил) `resync_all` по
    // `welcome` — флаг полёта не трогаем.
    if snap.epoch != epoch {
        debug!(
            symbol = %snap.symbol,
            snap_epoch = snap.epoch,
            epoch,
            "KuCoin Spot: snapshot from previous WS connection dropped"
        );
        return None;
    }
    state.bootstrap_in_flight = false;
    if state.book.ready {
        return None;
    }

    // Снимок старше начала буфера: кэш REST отстаёт от WS, а буфер непрерывен
    // и сошьётся со следующим, более новым снимком. Буфер храним, к порогу
    // purge не считаем, повтор — после паузы; флаг полёта остаётся, дельты до
    // повтора только копятся.
    if let Some(front) = state.buffer.front() {
        if front.sequence_start > snap.sequence + 1 {
            state.stale_snapshots += 1;
            let delay = stale_snapshot_delay(state.stale_snapshots);
            debug!(
                symbol = %snap.symbol,
                snap_seq = snap.sequence,
                buffer_start = front.sequence_start,
                retries = state.stale_snapshots,
                delay_ms = delay.as_millis() as u64,
                "KuCoin Spot: snapshot older than buffered deltas, retrying after REST cache refresh"
            );
            state.bootstrap_in_flight = true;
            return Some(delay);
        }
    }
    let mut prev_book = std::mem::take(&mut state.book);

    let mut new_book = LocalOrderBook::with_max_per_side(TOP_LEVELS);
    new_book.set_snapshot(
        snap.bids.iter().copied(),
        snap.asks.iter().copied(),
        snap.sequence,
    );

    // Дренируем буфер: устаревшие сообщения отбрасываются, первое применимое
    // перекрывает снимок, дальше цепочка без дыр (иначе — перезапрос).
    let mut bootstrap_failed = false;
    let mut last_event_time = snap.time;
    while let Some(diff) = state.buffer.pop_front() {
        match apply_l2(&mut new_book, &diff) {
            L2Apply::Stale => {}
            L2Apply::Gap => {
                warn!(
                    symbol = %snap.symbol,
                    snap_seq = snap.sequence,
                    local_seq = new_book.last_update_id,
                    event_start = diff.sequence_start,
                    "KuCoin Spot: snapshot does not stitch with buffered deltas, retrying"
                );
                bootstrap_failed = true;
                break;
            }
            L2Apply::Applied { .. } => last_event_time = diff.time,
        }
    }

    if bootstrap_failed {
        state.failed_bootstraps += 1;
        if state.failed_bootstraps == PURGE_AFTER_FAILURES && prev_book.last_update_id > 0 {
            let mut empty = LocalOrderBook::with_max_per_side(TOP_LEVELS);
            let (bids, asks) = empty.diff_against_prev(&prev_book, TOP_LEVELS);
            if !bids.is_empty() || !asks.is_empty() {
                warn!(
                    symbol = %snap.symbol,
                    failed = state.failed_bootstraps,
                    "KuCoin Spot: purging stale book after repeated bootstrap failures"
                );
                let ob = OrderBook {
                    exchange: EXCHANGE,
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
        // Книга остаётся не-ready, bootstrap перезапустит следующее сообщение.
        state.book = prev_book;
        state.buffer.clear();
        state.stale_snapshots = 0;
        return None;
    }

    info!(
        symbol = %snap.symbol,
        levels_bids = new_book.bids.len(),
        levels_asks = new_book.asks.len(),
        sequence = new_book.last_update_id,
        was_resync = prev_book.last_update_id > 0,
        stale_snapshots = state.stale_snapshots,
        "KuCoin Spot: local book initialized"
    );
    state.book = new_book;
    state.resync_count = 0;
    state.failed_bootstraps = 0;
    state.stale_snapshots = 0;

    let ob = if prev_book.last_update_id > 0 {
        let (bids, asks) = state.book.diff_against_prev(&prev_book, TOP_LEVELS);
        OrderBook {
            exchange: EXCHANGE,
            symbol: snap.symbol,
            bids,
            asks,
            timestamp_ms: last_event_time,
            sequence: Some(state.book.last_update_id),
        }
    } else {
        state
            .book
            .to_orderbook(EXCHANGE, snap.symbol, last_event_time, TOP_LEVELS)
    };
    let _ = out_tx.send(BookEvent::Book(ob)).await;
    None
}

/// Источник REST-снимков бутстрапа: в проде — `KucoinRest`, в тестах — фейк.
#[async_trait::async_trait]
trait SnapshotSource: Send + Sync {
    /// Полный стакан по ключу (без ключа — публичный `level2_100`).
    async fn full_orderbook(&self, symbol: &Symbol) -> Result<OrderBook>;
    /// Публичный `level2_100`.
    async fn public_orderbook(&self, symbol: &Symbol) -> Result<OrderBook>;
}

#[async_trait::async_trait]
impl SnapshotSource for KucoinRest {
    async fn full_orderbook(&self, symbol: &Symbol) -> Result<OrderBook> {
        KucoinRest::full_orderbook(self, symbol).await
    }

    async fn public_orderbook(&self, symbol: &Symbol) -> Result<OrderBook> {
        self.orderbook(symbol, 100).await
    }
}

fn spawn_bootstrap(
    symbol: Symbol,
    source: Arc<dyn SnapshotSource>,
    key_rejected: Arc<AtomicBool>,
    epoch: u64,
    delay: Duration,
    snap_tx: mpsc::Sender<SnapshotMsg>,
) {
    tokio::spawn(bootstrap_snapshot(
        symbol,
        source,
        key_rejected,
        epoch,
        delay,
        snap_tx,
    ));
}

/// REST-снимок одного символа: через глобальный лимитер, с повтором.
///
/// Отказ ключа (`GatewayError::Auth`: 401/403, коды 400001–400007) — до
/// конца WS-соединения снимки всех книг шарда берутся публичные
/// (`level2_100`, как без ключа) и сразу, без паузы; один `warn!` на
/// соединение. 429 (квота пула Spot) и прочие ошибки — экспоненциальный
/// backoff без отката. `delay` — пауза перед первым запросом (повтор после
/// снимка старше буфера ждёт обновления кэша REST).
async fn bootstrap_snapshot(
    symbol: Symbol,
    source: Arc<dyn SnapshotSource>,
    key_rejected: Arc<AtomicBool>,
    epoch: u64,
    delay: Duration,
    snap_tx: mpsc::Sender<SnapshotMsg>,
) {
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let mut backoff = Duration::from_secs(1);
    loop {
        // Шард вышел — снимок больше некому применять.
        if snap_tx.is_closed() {
            return;
        }
        spot_limiter().acquire(SNAPSHOT_WEIGHT).await;
        // Пока стояли в очереди лимитера, шард мог выйти — не тратим вес.
        if snap_tx.is_closed() {
            return;
        }
        let use_key = !key_rejected.load(Ordering::Relaxed);
        let result = if use_key {
            source.full_orderbook(&symbol).await
        } else {
            source.public_orderbook(&symbol).await
        };
        match result {
            Ok(ob) => {
                let Some(sequence) = ob.sequence else {
                    warn!(symbol = %symbol, "KuCoin Spot snapshot missing sequence, retrying");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                    continue;
                };
                let _ = snap_tx
                    .send(SnapshotMsg {
                        symbol,
                        epoch,
                        sequence,
                        time: ob.timestamp_ms,
                        bids: ob.bids.iter().map(|l| (l.price, l.qty)).collect(),
                        asks: ob.asks.iter().map(|l| (l.price, l.qty)).collect(),
                    })
                    .await;
                return;
            }
            Err(GatewayError::Auth { message, .. }) if use_key => {
                if !key_rejected.swap(true, Ordering::Relaxed) {
                    warn!(
                        symbol = %symbol,
                        "KuCoin: ключ отвергнут ({message}), стакан с публичного снимка 100 уровней"
                    );
                }
            }
            Err(e) => {
                let rate_limited = matches!(
                    e,
                    GatewayError::Rest {
                        status: Some(429),
                        ..
                    }
                );
                warn!(
                    symbol = %symbol,
                    error = %e,
                    rate_limited,
                    backoff_ms = backoff.as_millis() as u64,
                    "KuCoin Spot REST snapshot failed"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }
}

#[cfg(test)]
mod resync_tests {
    //! Сшивка `/market/level2` с REST-снимком: первое сообщение перекрывает
    //! снимок (`sequenceStart <= snapshot + 1`), внутри сообщения — только
    //! изменения новее книги, дальше `sequenceStart == sequenceEnd + 1`.
    use super::*;
    use rust_decimal_macros::dec;
    use serde_json::json;

    const S0: u64 = 1000;

    fn btc() -> Symbol {
        Symbol::new("BTC", "USDT")
    }

    fn change(price: Decimal, size: Decimal, sequence: u64) -> L2Change {
        L2Change {
            price,
            size,
            sequence,
        }
    }

    fn diff(start: u64, end: u64, asks: Vec<L2Change>) -> L2Diff {
        L2Diff {
            sequence_start: start,
            sequence_end: end,
            time: end,
            bids: vec![],
            asks,
        }
    }

    fn update(start: u64, end: u64, asks: &[(&str, &str, u64)]) -> KucoinWsL2Update {
        let asks: Vec<serde_json::Value> = asks
            .iter()
            .map(|(p, s, q)| json!([p, s, q.to_string()]))
            .collect();
        serde_json::from_value(json!({
            "changes": {"asks": asks, "bids": []},
            "sequenceStart": start,
            "sequenceEnd": end,
            "symbol": "BTC-USDT",
            "time": 1797420784026u64
        }))
        .expect("level2 update parses")
    }

    fn request(delay: Duration) -> SnapshotRequest {
        SnapshotRequest {
            symbol: btc(),
            delay,
        }
    }

    fn snapshot(sequence: u64, asks: Vec<(Decimal, Decimal)>) -> SnapshotMsg {
        SnapshotMsg {
            symbol: btc(),
            epoch: 0,
            sequence,
            time: 1,
            bids: vec![(dec!(70), dec!(5))],
            asks,
        }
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

    /// Шард с готовой книгой: снимок `S0` с асками 71×5 и 72×1.
    async fn ready_states(out_tx: &mpsc::Sender<BookEvent>) -> HashMap<Symbol, SymbolState> {
        let mut states = HashMap::from([(btc(), SymbolState::new())]);
        handle_snapshot(
            snapshot(S0, vec![(dec!(71), dec!(5)), (dec!(72), dec!(1))]),
            &mut states,
            out_tx,
            0,
        )
        .await;
        assert!(states[&btc()].book.ready);
        states
    }

    /// Буфер до снимка: старые сообщения отброшены, у перекрывающего
    /// применены только изменения новее снимка, цепочка доиграна.
    #[tokio::test]
    async fn snapshot_stitches_buffer_and_skips_old_changes() {
        let mut st = SymbolState::new();
        st.buffer
            .push_back(diff(990, 995, vec![change(dec!(71), dec!(1), 995)]));
        st.buffer.push_back(diff(
            998,
            S0 + 2,
            vec![
                change(dec!(71), dec!(9), S0),
                change(dec!(73), dec!(2), S0 + 2),
            ],
        ));
        st.buffer.push_back(diff(
            S0 + 3,
            S0 + 3,
            vec![change(dec!(72), dec!(0), S0 + 3)],
        ));
        let mut states = HashMap::from([(btc(), st)]);
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);

        handle_snapshot(
            snapshot(S0, vec![(dec!(71), dec!(5)), (dec!(72), dec!(1))]),
            &mut states,
            &out_tx,
            0,
        )
        .await;

        let book = &states[&btc()].book;
        assert!(book.ready);
        assert_eq!(book.last_update_id, S0 + 3);
        assert_eq!(
            book.asks.get(&dec!(71)),
            Some(&dec!(5)),
            "изменение не новее снимка пропущено"
        );
        assert_eq!(book.asks.get(&dec!(73)), Some(&dec!(2)));
        assert!(!book.asks.contains_key(&dec!(72)));
        let initial = out_rx
            .try_recv()
            .ok()
            .and_then(BookEvent::book)
            .expect("initial top emitted");
        assert_eq!(initial.asks.len(), 2);
    }

    /// Регрессия: дыра внутри буфера не ложится в книгу — bootstrap
    /// проваливается (счёт к purge), буфер очищается, снимок перезапросит
    /// следующее сообщение.
    #[tokio::test]
    async fn regression_unstitched_buffer_fails_bootstrap() {
        let (out_tx, _out_rx) = mpsc::channel::<BookEvent>(16);

        let mut hole = SymbolState::new();
        hole.buffer.push_back(diff(998, S0 + 3, vec![]));
        hole.buffer.push_back(diff(S0 + 8, S0 + 9, vec![]));
        let mut states = HashMap::from([(btc(), hole)]);
        let retry = handle_snapshot(snapshot(S0, vec![]), &mut states, &out_tx, 0).await;
        assert_eq!(retry, None);
        assert!(
            !states[&btc()].book.ready,
            "дыра внутри буфера легла в книгу"
        );
        assert_eq!(states[&btc()].failed_bootstraps, 1);
        assert!(states[&btc()].buffer.is_empty());
        assert!(!states[&btc()].bootstrap_in_flight);
    }

    /// Регрессия: снимок старше начала буфера (кэш REST отстаёт от WS на
    /// ≈1–1,5 с, проба 16.12: 39 повторов на 10 книг) — не провал. Буфер
    /// цел, к purge не считается, дельты до повтора только копятся, повтор —
    /// через паузу, растущую вдвое; более новый снимок сшивается с тем же
    /// буфером и эмитится.
    #[tokio::test]
    async fn regression_snapshot_older_than_buffer_keeps_buffer() {
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);
        let (boot_tx, mut boot_rx) = mpsc::unbounded_channel::<SnapshotRequest>();
        let mut st = SymbolState::new();
        st.bootstrap_in_flight = true;
        st.buffer.push_back(diff(
            S0 + 5,
            S0 + 6,
            vec![change(dec!(73), dec!(2), S0 + 6)],
        ));
        let mut states = HashMap::from([(btc(), st)]);

        let retry = handle_snapshot(snapshot(S0, vec![]), &mut states, &out_tx, 0).await;
        assert_eq!(retry, Some(STALE_SNAPSHOT_RETRY));
        let st = &states[&btc()];
        assert!(!st.book.ready);
        assert_eq!(st.buffer.len(), 1, "буфер сохранён");
        assert_eq!(st.failed_bootstraps, 0, "к purge не считается");
        assert!(st.bootstrap_in_flight, "повтор уже назначен");

        handle_l2_update(
            &update(S0 + 7, S0 + 7, &[("71", "4", S0 + 7)]),
            &mut states,
            &out_tx,
            &boot_tx,
        )
        .await;
        assert!(
            boot_rx.try_recv().is_err(),
            "дельта не запускает запрос сразу"
        );
        assert_eq!(states[&btc()].buffer.len(), 2);

        let retry = handle_snapshot(snapshot(S0 + 2, vec![]), &mut states, &out_tx, 0).await;
        assert_eq!(retry, Some(STALE_SNAPSHOT_RETRY * 2), "пауза растёт");
        assert!(out_rx.try_recv().is_err());

        let retry = handle_snapshot(
            snapshot(S0 + 4, vec![(dec!(71), dec!(5))]),
            &mut states,
            &out_tx,
            0,
        )
        .await;
        assert_eq!(retry, None);
        let st = &states[&btc()];
        assert!(st.book.ready, "новый снимок сшился с сохранённым буфером");
        assert_eq!(st.book.last_update_id, S0 + 7);
        assert_eq!(st.book.asks.get(&dec!(73)), Some(&dec!(2)));
        assert_eq!(st.book.asks.get(&dec!(71)), Some(&dec!(4)));
        assert_eq!(st.stale_snapshots, 0);
        assert!(out_rx.try_recv().is_ok(), "книга эмитится");
    }

    fn ws_message(json: serde_json::Value) -> KucoinWsMessage {
        serde_json::from_value(json).expect("ws message parses")
    }

    fn ws_l2(start: u64, end: u64, asks: &[(&str, &str, u64)]) -> KucoinWsMessage {
        let asks: Vec<serde_json::Value> = asks
            .iter()
            .map(|(p, s, q)| json!([p, s, q.to_string()]))
            .collect();
        ws_message(json!({
            "type": "message",
            "topic": "/market/level2:BTC-USDT",
            "subject": "trade.l2update",
            "data": {
                "changes": {"asks": asks, "bids": []},
                "sequenceStart": start,
                "sequenceEnd": end,
                "symbol": "BTC-USDT",
                "time": 1797420784026u64
            }
        }))
    }

    /// Даёт отработать задачам шарда и бутстрапа, не двигая время.
    async fn settle() {
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
    }

    /// Регрессия: после переподключения снимок ресинка запрашивался сразу,
    /// приходил раньше первой дельты нового соединения в пустой буфер, и
    /// первая дельта давала `sequence gap` (проба K5: 4 книги из 10). Теперь
    /// REST — не раньше `RESYNC_SNAPSHOT_DELAY`, к этому времени буфер не
    /// пуст, и снимок старше его начала идёт веткой «снимок старше буфера»
    /// (без эмита), а следующий сшивается.
    #[tokio::test(start_paused = true)]
    async fn regression_reconnect_snapshot_waits_for_new_stream() {
        let fake = FakeRest::new(vec![
            Ok(rest_book(S0)),
            Ok(rest_book(S0)),
            Ok(rest_book(S0 + 12)),
        ]);
        let (ws_tx, ws_rx) = mpsc::channel::<WsFrame<KucoinWsMessage>>(16);
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(64);
        let shard = tokio::spawn(maintain_l2(ws_rx, out_tx, fake.clone()));
        let welcome = || WsFrame::Data(ws_message(json!({"id": "1", "type": "welcome"})));

        ws_tx.send(welcome()).await.expect("shard alive");
        ws_tx
            .send(WsFrame::Data(ws_l2(S0 + 1, S0 + 1, &[("71", "4", S0 + 1)])))
            .await
            .expect("shard alive");
        settle().await;
        assert_eq!(fake.calls(), (1, 0));
        assert!(out_rx.try_recv().is_ok(), "книга холодного старта");

        ws_tx.send(welcome()).await.expect("shard alive");
        settle().await;
        tokio::time::advance(RESYNC_SNAPSHOT_DELAY - Duration::from_millis(1)).await;
        settle().await;
        assert_eq!(fake.calls(), (1, 0), "снимок ресинка раньше паузы");

        // Поток нового соединения начинается позже снимка + 1.
        ws_tx
            .send(WsFrame::Data(ws_l2(
                S0 + 10,
                S0 + 11,
                &[("73", "2", S0 + 11)],
            )))
            .await
            .expect("shard alive");
        tokio::time::advance(Duration::from_millis(2)).await;
        settle().await;
        assert_eq!(fake.calls(), (2, 0));
        assert!(
            out_rx.try_recv().is_err(),
            "снимок старше буфера не эмитится (а не ложится в пустой буфер)"
        );

        tokio::time::advance(STALE_SNAPSHOT_RETRY).await;
        settle().await;
        assert_eq!(fake.calls(), (3, 0));
        let resync = out_rx
            .try_recv()
            .ok()
            .and_then(BookEvent::book)
            .expect("ресинк эмитится");
        assert_eq!(resync.sequence, Some(S0 + 12));

        drop(ws_tx);
        shard.await.expect("shard exits");
    }

    /// Обрыв соединения: книги шарда объявлены несшитыми раньше `welcome`
    /// нового соединения.
    #[tokio::test(start_paused = true)]
    async fn disconnect_marks_all_shard_books_stale() {
        let fake = FakeRest::new(vec![Ok(rest_book(S0))]);
        let (ws_tx, ws_rx) = mpsc::channel::<WsFrame<KucoinWsMessage>>(16);
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(64);
        let shard = tokio::spawn(maintain_l2(ws_rx, out_tx, fake.clone()));

        ws_tx
            .send(WsFrame::Data(ws_message(
                json!({"id": "1", "type": "welcome"}),
            )))
            .await
            .expect("shard alive");
        ws_tx
            .send(WsFrame::Data(ws_l2(S0 + 1, S0 + 1, &[("71", "4", S0 + 1)])))
            .await
            .expect("shard alive");
        settle().await;
        assert!(
            matches!(out_rx.try_recv(), Ok(BookEvent::Book(_))),
            "книга холодного старта"
        );

        ws_tx
            .send(WsFrame::Disconnected)
            .await
            .expect("shard alive");
        settle().await;
        assert_stale(out_rx.try_recv().ok(), StaleReason::Disconnected);
        assert!(out_rx.try_recv().is_err());

        drop(ws_tx);
        shard.await.expect("shard exits");
    }

    /// Повтор снимка после паузы уходит в REST не раньше паузы.
    #[tokio::test(start_paused = true)]
    async fn delayed_snapshot_waits_before_rest() {
        let fake = FakeRest::new(vec![]);
        let key_rejected = Arc::new(AtomicBool::new(false));
        let (snap_tx, mut snap_rx) = mpsc::channel::<SnapshotMsg>(4);
        let task = tokio::spawn(bootstrap_snapshot(
            btc(),
            fake.clone(),
            key_rejected,
            0,
            STALE_SNAPSHOT_RETRY,
            snap_tx,
        ));
        tokio::task::yield_now().await;

        tokio::time::advance(STALE_SNAPSHOT_RETRY - Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(fake.calls(), (0, 0), "запрос раньше паузы");

        tokio::time::advance(Duration::from_millis(2)).await;
        task.await.expect("bootstrap task");
        assert_eq!(fake.calls(), (1, 0));
        assert!(snap_rx.try_recv().is_ok());
    }

    #[test]
    fn stale_snapshot_delay_doubles_to_cap() {
        let delays: Vec<u64> = (1..=6).map(|n| stale_snapshot_delay(n).as_secs()).collect();
        assert_eq!(delays, vec![1, 2, 4, 8, 8, 8]);
    }

    /// Регрессия: разрыв `sequenceStart` в живом потоке запрашивает один
    /// REST-снимок и до него не эмитит; следующие сообщения буферизуются.
    #[tokio::test]
    async fn regression_live_gap_requests_snapshot_once() {
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);
        let (boot_tx, mut boot_rx) = mpsc::unbounded_channel::<SnapshotRequest>();
        let mut states = ready_states(&out_tx).await;
        out_rx.try_recv().expect("initial top");

        handle_l2_update(
            &update(S0 + 1, S0 + 1, &[("71", "4", S0 + 1)]),
            &mut states,
            &out_tx,
            &boot_tx,
        )
        .await;
        let live = out_rx
            .try_recv()
            .ok()
            .and_then(BookEvent::book)
            .expect("сшитая дельта эмитится");
        assert_eq!(live.sequence, Some(S0 + 1));
        assert!(boot_rx.try_recv().is_err());

        handle_l2_update(
            &update(S0 + 5, S0 + 6, &[("71", "3", S0 + 6)]),
            &mut states,
            &out_tx,
            &boot_tx,
        )
        .await;
        assert_stale(out_rx.try_recv().ok(), StaleReason::SequenceGap);
        assert!(
            out_rx.try_recv().is_err(),
            "после разрыва книга не эмитится"
        );
        assert_eq!(boot_rx.try_recv().ok(), Some(request(Duration::ZERO)));
        assert!(!states[&btc()].book.ready);

        handle_l2_update(
            &update(S0 + 7, S0 + 7, &[("71", "2", S0 + 7)]),
            &mut states,
            &out_tx,
            &boot_tx,
        )
        .await;
        assert!(boot_rx.try_recv().is_err(), "один снимок на цикл ресинка");
        assert!(out_rx.try_recv().is_err(), "одна отметка на разрыв");
        assert_eq!(states[&btc()].buffer.len(), 2);
    }

    /// Регрессия: изменение с ценой 0 (правило доки KuCoin — игнорировать,
    /// `sequence` сдвинуть) не создаёт уровень и не эмитится: аск с ценой 0
    /// скрещивал книгу до ресинка. Следующее сообщение сшивается без разрыва.
    #[tokio::test]
    async fn regression_zero_price_change_moves_sequence_only() {
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);
        let (boot_tx, mut boot_rx) = mpsc::unbounded_channel::<SnapshotRequest>();
        let mut states = ready_states(&out_tx).await;
        out_rx.try_recv().expect("initial top");

        handle_l2_update(
            &update(S0 + 1, S0 + 1, &[("0", "1.5", S0 + 1)]),
            &mut states,
            &out_tx,
            &boot_tx,
        )
        .await;
        let book = &states[&btc()].book;
        assert!(
            !book.asks.contains_key(&Decimal::ZERO),
            "уровень с ценой 0 в книге"
        );
        assert_eq!(book.asks.keys().next(), Some(&dec!(71)), "книга скрещена");
        assert_eq!(book.last_update_id, S0 + 1, "sequence сдвинут");
        assert!(out_rx.try_recv().is_err(), "цена 0 не эмитится");

        handle_l2_update(
            &update(S0 + 2, S0 + 2, &[("71", "4", S0 + 2)]),
            &mut states,
            &out_tx,
            &boot_tx,
        )
        .await;
        assert!(boot_rx.try_recv().is_err(), "разрыва нет");
        let live = out_rx
            .try_recv()
            .ok()
            .and_then(BookEvent::book)
            .expect("следующее изменение эмитится");
        assert_eq!(live.sequence, Some(S0 + 2));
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

    /// Регрессия: после purge (три несшитых снимка подряд) потребитель снял
    /// книгу, а гейтвей держал прежнюю, и успешный ресинк присылал только
    /// разницу — неизменные уровни у потребителя не возвращались. После
    /// purge и ресинка зеркало потребителя совпадает с книгой гейтвея, в
    /// том числе когда книга на бирже не изменилась.
    #[tokio::test]
    async fn regression_resync_after_purge_restores_consumer_book() {
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(64);
        let (boot_tx, _boot_rx) = mpsc::unbounded_channel::<SnapshotRequest>();
        let mut states = ready_states(&out_tx).await;
        let mut mirror = LocalOrderBook::new();
        drain_into(&mut mirror, &mut out_rx);

        handle_l2_update(&update(S0 + 5, S0 + 6, &[]), &mut states, &out_tx, &boot_tx).await;
        let same_book = || vec![(dec!(71), dec!(5)), (dec!(72), dec!(1))];
        for _ in 0..PURGE_AFTER_FAILURES {
            let st = states.get_mut(&btc()).expect("symbol state");
            st.buffer.clear();
            st.buffer.push_back(diff(S0 + 1, S0 + 3, vec![]));
            st.buffer.push_back(diff(S0 + 8, S0 + 9, vec![]));
            handle_snapshot(snapshot(S0 + 1, same_book()), &mut states, &out_tx, 0).await;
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

        states.get_mut(&btc()).expect("symbol state").buffer.clear();
        handle_snapshot(snapshot(S0 + 20, same_book()), &mut states, &out_tx, 0).await;
        let events = drain_into(&mut mirror, &mut out_rx);
        assert!(
            matches!(events.as_slice(), [BookEvent::Book(_)]),
            "ресинк — Book: книга снова сшита, пришло {events:?}"
        );
        let book = &states[&btc()].book;
        assert!(book.ready);
        assert_eq!(
            (&mirror.bids, &mirror.asks),
            (&book.bids, &book.asks),
            "зеркало потребителя после purge и ресинка = книга гейтвея"
        );
    }

    /// Регрессия: ресинк эмитит diff против прежней книги — пропавший
    /// уровень приходит с qty=0.
    #[tokio::test]
    async fn regression_resync_emits_diff_against_prev() {
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);
        let (boot_tx, _boot_rx) = mpsc::unbounded_channel::<SnapshotRequest>();
        let mut states = ready_states(&out_tx).await;
        out_rx.try_recv().expect("initial top");

        handle_l2_update(&update(S0 + 5, S0 + 6, &[]), &mut states, &out_tx, &boot_tx).await;
        assert_stale(out_rx.try_recv().ok(), StaleReason::SequenceGap);
        handle_snapshot(
            snapshot(2000, vec![(dec!(71), dec!(3))]),
            &mut states,
            &out_tx,
            0,
        )
        .await;

        let diff = out_rx
            .try_recv()
            .ok()
            .and_then(BookEvent::book)
            .expect("diff emitted");
        let has = |p, q| diff.asks.iter().any(|l| l.price == p && l.qty == q);
        assert!(has(dec!(71), dec!(3)));
        assert!(has(dec!(72), dec!(0)), "пропавший уровень — qty=0");
        assert!(diff.bids.is_empty(), "неизменный bid в diff не попадает");
        assert_eq!(states[&btc()].book.last_update_id, 2000);
    }

    /// Регрессия: переподключение WS (новый `welcome`) — пропущенные без
    /// связи дельты не придут, все готовые книги идут в ресинк сразу.
    #[tokio::test]
    async fn regression_reconnect_resyncs_ready_books() {
        let (out_tx, _out_rx) = mpsc::channel::<BookEvent>(16);
        let (boot_tx, mut boot_rx) = mpsc::unbounded_channel::<SnapshotRequest>();
        let mut states = ready_states(&out_tx).await;
        let key_rejected = AtomicBool::new(false);
        let mut epoch = 0;

        resync_all(&mut states, &boot_tx, &key_rejected, &mut epoch);
        assert!(!states[&btc()].book.ready);
        assert_eq!(
            boot_rx.try_recv().ok(),
            Some(request(RESYNC_SNAPSHOT_DELAY)),
            "снимок ресинка — после паузы на старт потока нового соединения"
        );
        assert!(boot_rx.try_recv().is_err(), "один запрос на книгу");
    }

    /// Регрессия (ревью rc-1, Б1): снимок, запрошенный до обрыва WS и
    /// пришедший между обрывом и `welcome` нового соединения, применялся —
    /// поколение росло только на `welcome`. Потребитель после
    /// `Stale{Disconnected}` получал `Book` книги без пропущенного за обрыв и
    /// снимал отметку, а `welcome` затем молча уводил книгу в ресинк.
    /// Поколение кончается обрывом: такой снимок отбрасывается, и первый
    /// `Book` после `Stale` — ресинк нового соединения.
    #[tokio::test]
    async fn regression_snapshot_between_disconnect_and_welcome_is_dropped() {
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);
        let (boot_tx, mut boot_rx) = mpsc::unbounded_channel::<SnapshotRequest>();
        let mut states = ready_states(&out_tx).await;
        out_rx.try_recv().expect("initial top");
        let key_rejected = AtomicBool::new(false);
        let mut epoch = 0;

        // Разрыв в соединении 0 — снимок запрошен в поколении 0.
        handle_l2_update(&update(S0 + 5, S0 + 6, &[]), &mut states, &out_tx, &boot_tx).await;
        assert_stale(out_rx.try_recv().ok(), StaleReason::SequenceGap);
        assert_eq!(boot_rx.try_recv().ok(), Some(request(Duration::ZERO)));

        // Обрыв — отметка всех книг.
        handle_disconnect(&states, &out_tx, &mut epoch).await;
        assert_stale(out_rx.try_recv().ok(), StaleReason::Disconnected);

        // Снимок поколения 0 приходит раньше `welcome` — не применяется.
        let mut late = snapshot(S0 + 5, vec![(dec!(71), dec!(9))]);
        late.epoch = 0;
        handle_snapshot(late, &mut states, &out_tx, epoch).await;
        assert!(
            out_rx.try_recv().is_err(),
            "после Stale пришёл Book снимка мёртвого соединения"
        );
        assert!(!states[&btc()].book.ready);

        // `welcome` — ресинк; первый Book после Stale — снимок нового соединения.
        resync_all(&mut states, &boot_tx, &key_rejected, &mut epoch);
        assert_eq!(
            boot_rx.try_recv().ok(),
            Some(request(RESYNC_SNAPSHOT_DELAY))
        );
        let mut fresh = snapshot(2000, vec![(dec!(71), dec!(3))]);
        fresh.epoch = epoch;
        handle_snapshot(fresh, &mut states, &out_tx, epoch).await;
        assert!(states[&btc()].book.ready);
        assert!(
            matches!(out_rx.try_recv(), Ok(BookEvent::Book(_))),
            "ресинк нового соединения эмитится"
        );
    }

    /// Регрессия: снимок, запрошенный до переподключения WS и пришедший
    /// после, не ложится в книгу — в нём может не быть пропущенного за
    /// обрыв. Книга с бутстрапом в полёте перезапрашивается для нового
    /// соединения, и применяется только его снимок.
    #[tokio::test]
    async fn regression_snapshot_from_previous_connection_is_dropped() {
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);
        let (boot_tx, mut boot_rx) = mpsc::unbounded_channel::<SnapshotRequest>();
        let mut states = ready_states(&out_tx).await;
        out_rx.try_recv().expect("initial top");
        let key_rejected = AtomicBool::new(false);
        let mut epoch = 0;

        // Разрыв в соединении 0 — снимок запрошен и в полёте.
        handle_l2_update(&update(S0 + 5, S0 + 6, &[]), &mut states, &out_tx, &boot_tx).await;
        assert_eq!(boot_rx.try_recv().ok(), Some(request(Duration::ZERO)));
        assert_stale(out_rx.try_recv().ok(), StaleReason::SequenceGap);

        // Переподключение (соединение 1): книгу перезапрашиваем, хоть снимок и в полёте.
        resync_all(&mut states, &boot_tx, &key_rejected, &mut epoch);
        assert_eq!(epoch, 1, "новое соединение — новое поколение");
        assert_eq!(
            boot_rx.try_recv().ok(),
            Some(request(RESYNC_SNAPSHOT_DELAY)),
            "перезапрос для нового соединения"
        );

        let mut stale = snapshot(1500, vec![(dec!(71), dec!(9))]);
        stale.epoch = 0;
        handle_snapshot(stale, &mut states, &out_tx, epoch).await;
        assert!(
            !states[&btc()].book.ready,
            "снимок прошлого соединения применён"
        );
        assert!(out_rx.try_recv().is_err());
        assert!(
            states[&btc()].bootstrap_in_flight,
            "запрос нового соединения в полёте"
        );

        let mut fresh = snapshot(2000, vec![(dec!(71), dec!(3))]);
        fresh.epoch = epoch;
        handle_snapshot(fresh, &mut states, &out_tx, epoch).await;
        assert!(states[&btc()].book.ready);
        assert_eq!(states[&btc()].book.last_update_id, 2000);
        assert!(
            out_rx.try_recv().is_ok(),
            "снимок нового соединения эмитится"
        );
    }

    /// Фейковый REST: ответы полного стакана по очереди (дальше — успех),
    /// публичный снимок всегда успешен.
    struct FakeRest {
        full: std::sync::Mutex<VecDeque<Result<OrderBook>>>,
        full_calls: std::sync::atomic::AtomicUsize,
        public_calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeRest {
        fn new(full: Vec<Result<OrderBook>>) -> Arc<Self> {
            Arc::new(Self {
                full: std::sync::Mutex::new(full.into()),
                full_calls: Default::default(),
                public_calls: Default::default(),
            })
        }

        fn calls(&self) -> (usize, usize) {
            (
                self.full_calls.load(Ordering::Relaxed),
                self.public_calls.load(Ordering::Relaxed),
            )
        }
    }

    fn rest_book(sequence: u64) -> OrderBook {
        OrderBook {
            exchange: EXCHANGE,
            symbol: btc(),
            bids: vec![Level::new(dec!(70), dec!(5))],
            asks: vec![Level::new(dec!(71), dec!(5))],
            timestamp_ms: 1,
            sequence: Some(sequence),
        }
    }

    #[async_trait::async_trait]
    impl SnapshotSource for FakeRest {
        async fn full_orderbook(&self, _symbol: &Symbol) -> Result<OrderBook> {
            self.full_calls.fetch_add(1, Ordering::Relaxed);
            let next = self.full.lock().expect("fake lock").pop_front();
            next.unwrap_or_else(|| Ok(rest_book(S0)))
        }

        async fn public_orderbook(&self, _symbol: &Symbol) -> Result<OrderBook> {
            self.public_calls.fetch_add(1, Ordering::Relaxed);
            Ok(rest_book(S0))
        }
    }

    fn key_rejection() -> GatewayError {
        GatewayError::Auth {
            exchange: EXCHANGE,
            message: "code 400003, HTTP 401: The API key does not exist or site mismatch.".into(),
        }
    }

    /// Регрессия: отвергнутый ключ (401 `400003`) не оставляет книгу без
    /// данных — снимок берётся публичный, книга сшивается и эмитится; до
    /// конца соединения ключ больше не пробуем, после переподключения —
    /// снова.
    #[tokio::test]
    async fn regression_rejected_key_falls_back_to_public_snapshot() {
        let fake = FakeRest::new(vec![Err(key_rejection())]);
        let key_rejected = Arc::new(AtomicBool::new(false));
        let (snap_tx, mut snap_rx) = mpsc::channel::<SnapshotMsg>(4);

        bootstrap_snapshot(
            btc(),
            fake.clone(),
            key_rejected.clone(),
            0,
            Duration::ZERO,
            snap_tx.clone(),
        )
        .await;
        let snap = snap_rx.try_recv().expect("публичный снимок доставлен");
        assert_eq!(fake.calls(), (1, 1));
        assert!(key_rejected.load(Ordering::Relaxed));

        let mut st = SymbolState::new();
        st.buffer.push_back(diff(
            S0 + 1,
            S0 + 1,
            vec![change(dec!(73), dec!(2), S0 + 1)],
        ));
        let mut states = HashMap::from([(btc(), st)]);
        let (out_tx, mut out_rx) = mpsc::channel::<BookEvent>(16);
        handle_snapshot(snap, &mut states, &out_tx, 0).await;
        assert!(states[&btc()].book.ready);
        assert_eq!(states[&btc()].book.last_update_id, S0 + 1);
        let initial = out_rx
            .try_recv()
            .ok()
            .and_then(BookEvent::book)
            .expect("книга эмитится");
        assert_eq!(initial.asks.len(), 2);

        bootstrap_snapshot(
            btc(),
            fake.clone(),
            key_rejected.clone(),
            0,
            Duration::ZERO,
            snap_tx.clone(),
        )
        .await;
        assert_eq!(fake.calls(), (1, 2), "на том же соединении ключ не пробуем");

        let (boot_tx, _boot_rx) = mpsc::unbounded_channel::<SnapshotRequest>();
        resync_all(&mut states, &boot_tx, &key_rejected, &mut 0);
        assert!(
            !key_rejected.load(Ordering::Relaxed),
            "новое соединение — снова ключ"
        );
        bootstrap_snapshot(
            btc(),
            fake.clone(),
            key_rejected.clone(),
            0,
            Duration::ZERO,
            snap_tx,
        )
        .await;
        assert_eq!(fake.calls(), (2, 2));
    }

    /// 429 — не отказ ключа: повтор полного стакана после паузы, без отката
    /// на публичный снимок.
    #[tokio::test(start_paused = true)]
    async fn rate_limited_snapshot_retries_without_fallback() {
        let fake = FakeRest::new(vec![Err(GatewayError::Rest {
            exchange: EXCHANGE,
            message: r#"HTTP 429: {"code":"429000","msg":"Too Many Requests"}"#.into(),
            status: Some(429),
        })]);
        let key_rejected = Arc::new(AtomicBool::new(false));
        let (snap_tx, mut snap_rx) = mpsc::channel::<SnapshotMsg>(4);

        bootstrap_snapshot(
            btc(),
            fake.clone(),
            key_rejected.clone(),
            0,
            Duration::ZERO,
            snap_tx,
        )
        .await;
        let snap = snap_rx.try_recv().expect("снимок после повтора");
        assert_eq!(snap.sequence, S0);
        assert_eq!(
            fake.calls(),
            (2, 0),
            "повтор полным стаканом, без публичного"
        );
        assert!(!key_rejected.load(Ordering::Relaxed));
    }

    /// Регрессия: пара с не-ASCII именем (`币安人生-USDT` из `baseCurrency`
    /// v1) делала топик невалидным, и молчали все пары топика. Такая пара в
    /// топик не идёт, остальные подписываются; топики режутся по 100.
    #[test]
    fn regression_non_ascii_pair_does_not_silence_topic() {
        let mut symbols = vec![
            btc(),
            Symbol::new("币安人生", "USDT"),
            Symbol::new("ETH", "USDT"),
        ];
        assert_eq!(
            batch_topics("/market/level2", &symbols),
            vec!["/market/level2:BTC-USDT,ETH-USDT".to_string()]
        );

        symbols.extend((0..99).map(|i| Symbol::new(&format!("T{i}"), "USDT")));
        let topics = batch_topics("/market/match", &symbols);
        assert_eq!(topics.len(), 2, "101 ASCII-пара — два топика");
        assert!(topics.iter().all(|t| t.is_ascii()));
        assert_eq!(topics[1], "/market/match:T98-USDT");
    }

    /// Переполненный буфер выбрасывает старейшие сообщения, а не новые:
    /// снимок сшивается со свежими дельтами.
    #[test]
    fn full_buffer_drops_oldest() {
        let mut st = SymbolState::new();
        for seq in 1..=(MAX_BUFFER as u64 + 1) {
            buffer_diff(&mut st, diff(seq, seq, vec![]));
        }
        assert_eq!(st.buffer.len(), MAX_BUFFER);
        assert_eq!(st.buffer.front().map(|d| d.sequence_start), Some(2));
    }
}
