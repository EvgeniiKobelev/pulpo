use gateway_core::*;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::str::FromStr;

// ---------------------------------------------------------------------------
// Response wrapper
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct BitgetResponse<T> {
    pub code: String,
    pub msg: String,
    pub data: T,
}

// ---------------------------------------------------------------------------
// Symbols (GET /api/v3/market/instruments?category=SPOT)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct BitgetSymbolRaw {
    pub symbol: String,
    #[serde(rename = "baseCoin")]
    pub base_coin: String,
    #[serde(rename = "quoteCoin")]
    pub quote_coin: String,
    #[serde(rename = "pricePrecision")]
    pub price_precision: String,
    #[serde(rename = "quantityPrecision")]
    pub quantity_precision: String,
    pub status: String,
    #[serde(rename = "minOrderAmount")]
    pub min_order_amount: String,
    /// `"yes"` у токенизированных акций (rToken) — см. `is_tokenized_stock`.
    #[serde(default, rename = "isReality")]
    pub is_reality: Option<String>,
}

/// Токенизированная акция Bitget (rToken: `rCVCO`, `rSPY`, `rNVDA`). Сверка
/// V3 16.12.2026: `isReality = "yes"` у 3090 спот-пар, все — акции в USDT,
/// ровно те же, что прежнее правило v2 «`areaSymbol = "yes"` + база `r` +
/// тикер». Нужных потребителям данных у них нет и в V3: `books` и `books5`
/// подписываются, но молчат, `publicTrade` — ошибка `30001 … doesn't exist`,
/// REST-стакан — 1 уровень на сторону, живой только топ-1 `books1`. Поле
/// `symbolType` для отсечения не годится: у живой PREOPAIUSDT `stock`, но
/// `isReality = "no"`; живые пары с `areaSymbol = "yes"` (PI, SOPH, USDGO)
/// тоже `isReality = "no"`.
fn is_tokenized_stock(raw: &BitgetSymbolRaw) -> bool {
    raw.is_reality.as_deref() == Some("yes")
}

pub fn symbols_to_exchange_info(symbols: Vec<BitgetSymbolRaw>) -> ExchangeInfo {
    let list = symbols
        .into_iter()
        .map(|raw| {
            // Акцию торгуемой не считаем, иначе потребители подписывают
            // тысячи молчащих книг и сделок.
            let status = if is_tokenized_stock(&raw) {
                SymbolStatus::Unknown
            } else {
                bitget_status_to_unified(&raw.status)
            };
            let base_precision: u8 = raw.quantity_precision.parse().unwrap_or(0);
            let quote_precision: u8 = raw.price_precision.parse().unwrap_or(0);
            let min_notional = Decimal::from_str(&raw.min_order_amount).ok();

            SymbolInfo {
                symbol: Symbol::new(&raw.base_coin, &raw.quote_coin),
                raw_symbol: raw.symbol,
                status,
                base_precision,
                quote_precision,
                min_qty: None,
                min_notional,
                tick_size: None,
            }
        })
        .collect();

    ExchangeInfo {
        exchange: ExchangeId::BitgetSpot,
        symbols: list,
    }
}

// ---------------------------------------------------------------------------
// OrderBook (GET /api/v3/market/orderbook)
// ---------------------------------------------------------------------------

/// Уровни REST V3 — JSON-числа, мелкие цены в научной нотации
/// (`[[2.033E-10,67461368389],…]`).
#[derive(Debug, Deserialize)]
pub struct BitgetOrderBookData {
    #[serde(rename = "a")]
    pub asks: Vec<[serde_json::Value; 2]>,
    #[serde(rename = "b")]
    pub bids: Vec<[serde_json::Value; 2]>,
    pub ts: String,
}

impl BitgetOrderBookData {
    pub fn into_orderbook(self, symbol: Symbol) -> OrderBook {
        OrderBook {
            exchange: ExchangeId::BitgetSpot,
            symbol,
            bids: parse_levels(&self.bids),
            asks: parse_levels(&self.asks),
            timestamp_ms: self.ts.parse::<u64>().unwrap_or(0),
            sequence: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Trades (GET /api/v3/market/fills)
// ---------------------------------------------------------------------------

/// Сделка REST V3. Поля `symbol` в ответе нет — символ передаёт вызывающий.
#[derive(Debug, Deserialize)]
pub struct BitgetTradeRaw {
    #[serde(rename = "execId")]
    pub trade_id: String,
    pub side: String,
    pub price: String,
    pub size: String,
    pub ts: String,
}

impl BitgetTradeRaw {
    pub fn into_trade(self, symbol: Symbol) -> Trade {
        let side = match self.side.as_str() {
            "buy" | "Buy" => Side::Buy,
            _ => Side::Sell,
        };
        Trade {
            exchange: ExchangeId::BitgetSpot,
            symbol,
            price: Decimal::from_str(&self.price).unwrap_or_default(),
            qty: Decimal::from_str(&self.size).unwrap_or_default(),
            side,
            timestamp_ms: self.ts.parse::<u64>().unwrap_or(0),
            trade_id: Some(self.trade_id),
        }
    }
}

// ---------------------------------------------------------------------------
// Tickers (GET /api/v3/market/tickers)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct BitgetTickerRaw {
    pub symbol: String,
    #[serde(rename = "lastPrice")]
    pub last_price: String,
    #[serde(rename = "bid1Price")]
    pub bid1_price: String,
    #[serde(rename = "ask1Price")]
    pub ask1_price: String,
    #[serde(rename = "volume24h")]
    pub volume_24h: String,
    #[serde(rename = "price24hPcnt")]
    pub price_24h_pcnt: String,
    pub ts: String,
}

impl BitgetTickerRaw {
    pub fn into_ticker(self) -> Ticker {
        let symbol = bitget_symbol_to_unified(&self.symbol);
        Ticker {
            exchange: ExchangeId::BitgetSpot,
            symbol,
            last_price: Decimal::from_str(&self.last_price).unwrap_or_default(),
            bid: Decimal::from_str(&self.bid1_price).ok(),
            ask: Decimal::from_str(&self.ask1_price).ok(),
            volume_24h: Decimal::from_str(&self.volume_24h).unwrap_or_default(),
            price_change_pct_24h: Decimal::from_str(&self.price_24h_pcnt).ok(),
            timestamp_ms: self.ts.parse::<u64>().unwrap_or(0),
        }
    }
}

// ---------------------------------------------------------------------------
// Klines (GET /api/v3/market/candles)
// ---------------------------------------------------------------------------

/// Свечи из ответа `candles` в порядке ответа: Bitget отдаёт их от старых к
/// новым (v2 и V3, сверено 16.12.2026), разворачивать не нужно.
pub fn parse_kline_rows(rows: &[Vec<String>], symbol: &Symbol) -> Vec<Candle> {
    rows.iter()
        .filter_map(|row| parse_kline_row(row, symbol.clone()))
        .collect()
}

/// Parse a single Bitget kline row into a Candle.
///
/// Row format: [ts, open, high, low, close, baseVol, quoteVol] (V3; v2 — ещё usdtVol)
pub fn parse_kline_row(row: &[String], symbol: Symbol) -> Option<Candle> {
    if row.len() < 6 {
        return None;
    }
    let open_time_ms = row[0].parse::<u64>().ok()?;
    let open = Decimal::from_str(&row[1]).ok()?;
    let high = Decimal::from_str(&row[2]).ok()?;
    let low = Decimal::from_str(&row[3]).ok()?;
    let close = Decimal::from_str(&row[4]).ok()?;
    let volume = Decimal::from_str(&row[5]).ok()?;

    Some(Candle {
        exchange: ExchangeId::BitgetSpot,
        symbol,
        open,
        high,
        low,
        close,
        volume,
        open_time_ms,
        close_time_ms: 0,
        is_closed: true,
    })
}

// ---------------------------------------------------------------------------
// WebSocket types
// ---------------------------------------------------------------------------

/// Сделка топика `publicTrade` V3: `{i, p, v, S, T, L, isRPI}`.
#[derive(Debug, Deserialize)]
pub struct BitgetWsTradeRaw {
    #[serde(rename = "i")]
    pub trade_id: String,
    #[serde(rename = "S")]
    pub side: String,
    #[serde(rename = "p")]
    pub price: String,
    #[serde(rename = "v")]
    pub size: String,
    #[serde(rename = "T")]
    pub ts: String,
}

impl BitgetWsTradeRaw {
    pub fn into_trade(self, symbol: Symbol) -> Trade {
        let side = match self.side.as_str() {
            "buy" | "Buy" => Side::Buy,
            _ => Side::Sell,
        };
        Trade {
            exchange: ExchangeId::BitgetSpot,
            symbol,
            price: Decimal::from_str(&self.price).unwrap_or_default(),
            qty: Decimal::from_str(&self.size).unwrap_or_default(),
            side,
            timestamp_ms: self.ts.parse::<u64>().unwrap_or(0),
            trade_id: Some(self.trade_id),
        }
    }
}

/// Книга топика `books` V3: `{a, b, seq, pseq, ts, maxdepth}`.
#[derive(Debug, Deserialize)]
pub struct BitgetWsOrderBook {
    #[serde(rename = "a")]
    pub asks: Vec<[serde_json::Value; 2]>,
    #[serde(rename = "b")]
    pub bids: Vec<[serde_json::Value; 2]>,
    pub ts: String,
    /// Текущий sequence id.
    #[serde(default)]
    pub seq: Option<u64>,
    /// Предыдущий sequence id (используется в канале `books`: на snapshot pseq
    /// отсутствует/0; на update pseq == seq предыдущего сообщения).
    #[serde(default)]
    pub pseq: Option<u64>,
}

impl BitgetWsOrderBook {
    pub fn into_orderbook(self, symbol: Symbol) -> OrderBook {
        OrderBook {
            exchange: ExchangeId::BitgetSpot,
            symbol,
            bids: parse_levels(&self.bids),
            asks: parse_levels(&self.asks),
            timestamp_ms: self.ts.parse::<u64>().unwrap_or(0),
            sequence: self.seq,
        }
    }
}

/// Парсер уровней с публичным доступом — используется LocalOrderBook'ом
/// в ws.rs для применения diff'ов.
pub fn parse_book_levels(raw: &[[serde_json::Value; 2]]) -> Vec<(Decimal, Decimal)> {
    raw.iter()
        .filter_map(|pair| {
            let price = json_value_to_decimal(&pair[0])?;
            let qty = json_value_to_decimal(&pair[1])?;
            Some((price, qty))
        })
        .collect()
}

/// Свеча топика `kline` V3 — объект, а не массив строк, как в v2.
#[derive(Debug, Deserialize)]
pub struct BitgetWsKlineRaw {
    pub start: String,
    pub open: String,
    pub high: String,
    pub low: String,
    pub close: String,
    pub volume: String,
}

impl BitgetWsKlineRaw {
    pub fn into_candle(self, symbol: Symbol) -> Option<Candle> {
        Some(Candle {
            exchange: ExchangeId::BitgetSpot,
            symbol,
            open: Decimal::from_str(&self.open).ok()?,
            high: Decimal::from_str(&self.high).ok()?,
            low: Decimal::from_str(&self.low).ok()?,
            close: Decimal::from_str(&self.close).ok()?,
            volume: Decimal::from_str(&self.volume).ok()?,
            open_time_ms: self.start.parse::<u64>().ok()?,
            close_time_ms: 0,
            is_closed: true,
        })
    }
}

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

/// Convert a JSON value (string or number) to its string representation.
fn json_value_to_str(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Decimal из уровня книги: строка (WS) или число (REST V3). Мелкие цены
/// REST V3 — в научной нотации (`2.033E-10`, serde_json печатает
/// `2.033e-10`), их `from_str` не берёт — разбираем `from_scientific`, точно.
fn json_value_to_decimal(v: &serde_json::Value) -> Option<Decimal> {
    let s = json_value_to_str(v)?;
    Decimal::from_str(&s)
        .or_else(|_| Decimal::from_scientific(&s))
        .ok()
}

fn parse_levels(raw: &[[serde_json::Value; 2]]) -> Vec<Level> {
    raw.iter()
        .filter_map(|pair| {
            let price = json_value_to_decimal(&pair[0])?;
            let qty = json_value_to_decimal(&pair[1])?;
            Some(Level::new(price, qty))
        })
        .collect()
}

/// Convert a unified Symbol to a Bitget raw symbol string (e.g. "BTCUSDT").
pub fn unified_to_bitget(symbol: &Symbol) -> String {
    format!("{}{}", symbol.base, symbol.quote)
}

/// Котировки спота Bitget (`quoteCoin` V3 instruments 16.12.2026, плюс
/// прежний `DAI`) — от длинных к коротким: побеждает самый длинный суффикс,
/// иначе `BTCRLUSD` разобрался бы как `BTCRL` + `USD`. Сверка на всех 3652
/// спот-парах V3 и 923 контрактах USDT-FUTURES — расхождений с
/// `baseCoin`/`quoteCoin` 0.
const KNOWN_QUOTES: &[&str] = &[
    "RLUSD", "USDT", "USDC", "USD1", "USDE", "BTC", "ETH", "DAI", "EUR", "BRL", "USD", "SOL",
    "VND", "U",
];

/// Convert a Bitget raw symbol string (e.g. "BTCUSDT") to a unified Symbol.
pub fn bitget_symbol_to_unified(raw: &str) -> Symbol {
    let upper = raw.to_uppercase();
    for quote in KNOWN_QUOTES {
        if upper.ends_with(quote) {
            let base = &upper[..upper.len() - quote.len()];
            if !base.is_empty() {
                return Symbol::new(base, *quote);
            }
        }
    }
    Symbol::new(&upper, "")
}

/// Интервал V3 — REST `interval=` и поле `interval` WS-топика `kline`
/// (`1h` вместо `1H` — ошибка `40020`).
pub fn interval_to_bitget_v3(interval: Interval) -> &'static str {
    match interval {
        Interval::S1 => "1m", // S1 unsupported, fallback to 1m
        Interval::M1 => "1m",
        Interval::M3 => "3m",
        Interval::M5 => "5m",
        Interval::M15 => "15m",
        Interval::M30 => "30m",
        Interval::H1 => "1H",
        Interval::H4 => "4H",
        Interval::D1 => "1D",
        Interval::W1 => "1W",
    }
}

/// Map a Bitget status string to a unified SymbolStatus.
///
/// `limit_open` — статус спота V3 у пар, которые в v2 были `halt`
/// (WEETHUSDT, USDSUSDT и ещё 4 на 16.12.2026).
pub fn bitget_status_to_unified(status: &str) -> SymbolStatus {
    match status {
        "online" | "normal" => SymbolStatus::Trading,
        "halt" | "limit_open" => SymbolStatus::Halted,
        _ => SymbolStatus::Unknown,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn test_interval_to_bitget_v3() {
        assert_eq!(interval_to_bitget_v3(Interval::S1), "1m");
        assert_eq!(interval_to_bitget_v3(Interval::M1), "1m");
        assert_eq!(interval_to_bitget_v3(Interval::M3), "3m");
        assert_eq!(interval_to_bitget_v3(Interval::M5), "5m");
        assert_eq!(interval_to_bitget_v3(Interval::M15), "15m");
        assert_eq!(interval_to_bitget_v3(Interval::M30), "30m");
        assert_eq!(interval_to_bitget_v3(Interval::H1), "1H");
        assert_eq!(interval_to_bitget_v3(Interval::H4), "4H");
        assert_eq!(interval_to_bitget_v3(Interval::D1), "1D");
        assert_eq!(interval_to_bitget_v3(Interval::W1), "1W");
    }

    #[test]
    fn test_symbol_conversion() {
        let sym = Symbol::new("BTC", "USDT");
        assert_eq!(unified_to_bitget(&sym), "BTCUSDT");

        let sym2 = Symbol::new("ETH", "BTC");
        assert_eq!(unified_to_bitget(&sym2), "ETHBTC");

        let u1 = bitget_symbol_to_unified("BTCUSDT");
        assert_eq!(u1.base, "BTC");
        assert_eq!(u1.quote, "USDT");

        let u2 = bitget_symbol_to_unified("ETHBTC");
        assert_eq!(u2.base, "ETH");
        assert_eq!(u2.quote, "BTC");

        let u3 = bitget_symbol_to_unified("SOLUSDC");
        assert_eq!(u3.base, "SOL");
        assert_eq!(u3.quote, "USDC");

        let u4 = bitget_symbol_to_unified("BTCDAI");
        assert_eq!(u4.base, "BTC");
        assert_eq!(u4.quote, "DAI");

        let u5 = bitget_symbol_to_unified("ETHEUR");
        assert_eq!(u5.base, "ETH");
        assert_eq!(u5.quote, "EUR");
    }

    /// Регрессия: котировки V3 спота (`USD1`, `BRL`, `USD`, `USDE`, `RLUSD`,
    /// `SOL`, `U`, `VND`) не разбирались — символ без котировки
    /// (`BTCRLUSD` → `BTCRLUSD`/""), а книга и сделки по WS — под чужим
    /// символом. Символы — живые пары V3 instruments 16.12.2026; самый
    /// длинный суффикс побеждает короткий (`RLUSD`, не `USD`).
    #[test]
    fn test_symbol_conversion_v3_quotes() {
        let cases = [
            ("BTCRLUSD", "BTC", "RLUSD"),
            ("USDTUSD", "USDT", "USD"),
            ("USDGOUSD", "USDGO", "USD"),
            ("BTCUSD1", "BTC", "USD1"),
            ("ETHUSDE", "ETH", "USDE"),
            ("BTCU", "BTC", "U"),
            ("BGSOLSOL", "BGSOL", "SOL"),
            ("USDTVND", "USDT", "VND"),
            ("BTCBRL", "BTC", "BRL"),
            ("BTCUSDT", "BTC", "USDT"),
        ];
        for (raw, base, quote) in cases {
            assert_eq!(
                bitget_symbol_to_unified(raw),
                Symbol::new(base, quote),
                "{raw}"
            );
        }
        assert!(
            KNOWN_QUOTES.windows(2).all(|w| w[0].len() >= w[1].len()),
            "котировки — от длинных к коротким"
        );
    }

    #[test]
    fn test_bitget_status() {
        assert_eq!(bitget_status_to_unified("online"), SymbolStatus::Trading);
        assert_eq!(bitget_status_to_unified("halt"), SymbolStatus::Halted);
        assert_eq!(bitget_status_to_unified("limit_open"), SymbolStatus::Halted);
        assert_eq!(bitget_status_to_unified("offline"), SymbolStatus::Unknown);
        assert_eq!(bitget_status_to_unified("other"), SymbolStatus::Unknown);
        assert_eq!(bitget_status_to_unified(""), SymbolStatus::Unknown);
    }

    #[test]
    fn test_response_wrapper_deserialization() {
        let raw: BitgetResponse<Vec<serde_json::Value>> = serde_json::from_str(
            r#"{
                "code": "00000",
                "msg": "success",
                "requestTime": 1797446849553,
                "data": [{"key": "value"}]
            }"#,
        )
        .unwrap();

        assert_eq!(raw.code, "00000");
        assert_eq!(raw.msg, "success");
        assert_eq!(raw.data.len(), 1);
    }

    #[test]
    fn test_orderbook_conversion() {
        let raw: BitgetOrderBookData = serde_json::from_str(
            r#"{
                "a": [[42775.24, 0.437684]],
                "b": [[42775.23, 1.5], [42775.2, 0.000179]],
                "ts": "1797446192565"
            }"#,
        )
        .unwrap();

        let ob = raw.into_orderbook(Symbol::new("BTC", "USDT"));
        assert_eq!(ob.exchange, ExchangeId::BitgetSpot);
        assert_eq!(ob.symbol.base, "BTC");
        assert_eq!(ob.symbol.quote, "USDT");
        assert_eq!(ob.bids.len(), 2);
        assert_eq!(ob.asks.len(), 1);
        assert_eq!(ob.bids[0].price, dec!(42775.23));
        assert_eq!(ob.bids[0].qty, dec!(1.5));
        assert_eq!(ob.bids[1].qty, dec!(0.000179));
        assert_eq!(ob.asks[0].price, dec!(42775.24));
        assert_eq!(ob.asks[0].qty, dec!(0.437684));
        assert!(ob.sequence.is_none());
        assert_eq!(ob.timestamp_ms, 1797446192565);
    }

    /// Регрессия: REST V3 отдаёт уровни числами, мелкие цены — в научной
    /// нотации; разбор через `Decimal::from_str` молча выбрасывал такой
    /// уровень. Кадр — `/api/v3/market/orderbook` BABYDOGEUSDT 16.12.2026.
    #[test]
    fn test_orderbook_scientific_notation() {
        let raw: BitgetOrderBookData = serde_json::from_str(
            r#"{"a":[[2.033E-10,67461368389]],"b":[[2.030E-10,4558005643240]],"ts":"1797446849258"}"#,
        )
        .unwrap();

        let ob = raw.into_orderbook(Symbol::new("BABYDOGE", "USDT"));
        assert_eq!(ob.asks.len(), 1);
        assert_eq!(ob.bids.len(), 1);
        assert_eq!(ob.asks[0].price, dec!(0.0000000002033));
        assert_eq!(ob.asks[0].qty, dec!(67461368389));
        assert_eq!(ob.bids[0].price, dec!(0.000000000203));
        assert_eq!(ob.bids[0].qty, dec!(4558005643240));
    }

    #[test]
    fn test_trade_conversion() {
        let raw: BitgetTradeRaw = serde_json::from_str(
            r#"{
                "execId": "1517164789349728256",
                "price": "42779.77",
                "size": "0.007049",
                "side": "buy",
                "ts": "1797446194016",
                "execLinkId": "1517164789349728257",
                "isRPI": "NO"
            }"#,
        )
        .unwrap();

        let trade = raw.into_trade(Symbol::new("BTC", "USDT"));
        assert_eq!(trade.exchange, ExchangeId::BitgetSpot);
        assert_eq!(trade.symbol.base, "BTC");
        assert_eq!(trade.symbol.quote, "USDT");
        assert_eq!(trade.price, dec!(42779.77));
        assert_eq!(trade.qty, dec!(0.007049));
        assert_eq!(trade.side, Side::Buy);
        assert_eq!(trade.trade_id, Some("1517164789349728256".to_string()));
        assert_eq!(trade.timestamp_ms, 1797446194016);
    }

    #[test]
    fn test_trade_sell_side() {
        let raw = BitgetTradeRaw {
            trade_id: "def456".to_string(),
            price: "50000.00".to_string(),
            size: "0.01".to_string(),
            side: "sell".to_string(),
            ts: "1700000000001".to_string(),
        };
        let trade = raw.into_trade(Symbol::new("BTC", "USDT"));
        assert_eq!(trade.side, Side::Sell);
    }

    #[test]
    fn test_ticker_conversion() {
        let raw: BitgetTickerRaw = serde_json::from_str(
            r#"{
                "category": "SPOT",
                "symbol": "BTCUSDT",
                "ts": "1797446848142",
                "lastPrice": "43183.57",
                "openPrice24h": "45307.75",
                "highPrice24h": "45788.51",
                "lowPrice24h": "42511.12",
                "ask1Price": "43183.69",
                "bid1Price": "43183.68",
                "bid1Size": "0.490594",
                "ask1Size": "0.099402",
                "price24hPcnt": "-0.04688",
                "volume24h": "9560.095187",
                "turnover24h": "422072581.073173",
                "platformTurnover24h": ""
            }"#,
        )
        .unwrap();

        let ticker = raw.into_ticker();
        assert_eq!(ticker.exchange, ExchangeId::BitgetSpot);
        assert_eq!(ticker.symbol.base, "BTC");
        assert_eq!(ticker.symbol.quote, "USDT");
        assert_eq!(ticker.last_price, dec!(43183.57));
        assert_eq!(ticker.bid, Some(dec!(43183.68)));
        assert_eq!(ticker.ask, Some(dec!(43183.69)));
        assert_eq!(ticker.volume_24h, dec!(9560.095187));
        assert_eq!(ticker.price_change_pct_24h, Some(dec!(-0.04688)));
        assert_eq!(ticker.timestamp_ms, 1797446848142);
    }

    /// Регрессия: `candles()` разворачивал ответ («Bitget returns newest
    /// first») и отдавал свечи от новых к старым. Bitget отдаёт их по
    /// возрастанию — кадр `/api/v3/market/candles` BTCUSDT 1m 16.12.2026.
    #[test]
    fn test_kline_rows_keep_ascending_order() {
        let rows: Vec<Vec<String>> = serde_json::from_str(
            r#"[["1797446640000","42959.98","43031.33","42957.25","43009.7","30.994416","1332691.79457504"],
                ["1797446700000","43009.7","43059.24","42985","43051.5","3.811347","163930.33822721"],
                ["1797446760000","43051.5","43136.36","43051.5","43095.45","8.046796","346734.5316511"]]"#,
        )
        .unwrap();
        let candles = parse_kline_rows(&rows, &Symbol::new("BTC", "USDT"));
        let times: Vec<u64> = candles.iter().map(|c| c.open_time_ms).collect();
        assert_eq!(times, vec![1797446640000, 1797446700000, 1797446760000]);
        assert_eq!(candles[2].close, dec!(43095.45));
        assert_eq!(candles[2].volume, dec!(8.046796));
    }

    #[test]
    fn test_parse_kline_row() {
        let row = vec![
            "1700000000000".to_string(),
            "50000.00".to_string(),
            "50200.00".to_string(),
            "49900.00".to_string(),
            "50100.00".to_string(),
            "100.5".to_string(),
            "5025000.00".to_string(),
            "5025000.00".to_string(),
        ];

        let candle = parse_kline_row(&row, Symbol::new("BTC", "USDT")).unwrap();
        assert_eq!(candle.exchange, ExchangeId::BitgetSpot);
        assert_eq!(candle.symbol.base, "BTC");
        assert_eq!(candle.open, dec!(50000.00));
        assert_eq!(candle.high, dec!(50200.00));
        assert_eq!(candle.low, dec!(49900.00));
        assert_eq!(candle.close, dec!(50100.00));
        assert_eq!(candle.volume, dec!(100.5));
        assert_eq!(candle.open_time_ms, 1700000000000);
        assert!(candle.is_closed);
    }

    #[test]
    fn test_parse_kline_row_too_short() {
        let row = vec!["1700000000000".to_string(), "50000.00".to_string()];
        assert!(parse_kline_row(&row, Symbol::new("BTC", "USDT")).is_none());
    }

    /// Кадр `publicTrade` V3 BTCUSDT 16.12.2026 (элемент `data`).
    #[test]
    fn test_ws_trade_conversion() {
        let raw: BitgetWsTradeRaw = serde_json::from_str(
            r#"{
                "i": "1517164884803698690",
                "p": "42783.03",
                "v": "0.000001",
                "S": "buy",
                "T": "1797446216774",
                "L": "1517164884803698691",
                "isRPI": "no"
            }"#,
        )
        .unwrap();

        let trade = raw.into_trade(Symbol::new("BTC", "USDT"));
        assert_eq!(trade.symbol.base, "BTC");
        assert_eq!(trade.symbol.quote, "USDT");
        assert_eq!(trade.price, dec!(42783.03));
        assert_eq!(trade.qty, dec!(0.000001));
        assert_eq!(trade.side, Side::Buy);
        assert_eq!(trade.trade_id, Some("1517164884803698690".to_string()));
        assert_eq!(trade.timestamp_ms, 1797446216774);
    }

    /// Кадр `books` V3 BTCUSDT 16.12.2026 (элемент `data`, уровни обрезаны).
    #[test]
    fn test_ws_orderbook_conversion() {
        let raw: BitgetWsOrderBook = serde_json::from_str(
            r#"{
                "a": [["42783.85", "0"], ["42785.03", "0.116512"]],
                "b": [["42778.17", "0.391958"]],
                "seq": 1146029815283,
                "pseq": 1146029813782,
                "ts": "1797446216763",
                "maxdepth": "1000"
            }"#,
        )
        .unwrap();

        assert_eq!(raw.pseq, Some(1146029813782));
        let ob = raw.into_orderbook(Symbol::new("BTC", "USDT"));
        assert_eq!(ob.exchange, ExchangeId::BitgetSpot);
        assert_eq!(ob.symbol.base, "BTC");
        assert_eq!(ob.symbol.quote, "USDT");
        assert_eq!(ob.bids.len(), 1);
        assert_eq!(ob.asks.len(), 2);
        assert_eq!(ob.bids[0].price, dec!(42778.17));
        assert_eq!(ob.asks[0].qty, dec!(0));
        assert_eq!(ob.asks[1].price, dec!(42785.03));
        assert_eq!(ob.sequence, Some(1146029815283));
        assert_eq!(ob.timestamp_ms, 1797446216763);
    }

    /// Кадр `kline` V3 BTCUSDT 1m 16.12.2026 (элемент `data`).
    #[test]
    fn test_ws_kline_conversion() {
        let raw: BitgetWsKlineRaw = serde_json::from_str(
            r#"{
                "start": "1797446460000",
                "open": "42850",
                "close": "42888.37",
                "high": "42888.37",
                "low": "42850",
                "volume": "1.079951",
                "turnover": "46288.07401897"
            }"#,
        )
        .unwrap();

        let candle = raw.into_candle(Symbol::new("BTC", "USDT")).unwrap();
        assert_eq!(candle.exchange, ExchangeId::BitgetSpot);
        assert_eq!(candle.open_time_ms, 1797446460000);
        assert_eq!(candle.open, dec!(42850));
        assert_eq!(candle.high, dec!(42888.37));
        assert_eq!(candle.low, dec!(42850));
        assert_eq!(candle.close, dec!(42888.37));
        assert_eq!(candle.volume, dec!(1.079951));
    }

    #[test]
    fn test_ws_orderbook_no_seq() {
        let raw: BitgetWsOrderBook = serde_json::from_str(
            r#"{
                "a": [],
                "b": [],
                "ts": "0"
            }"#,
        )
        .unwrap();

        let ob = raw.into_orderbook(Symbol::new("BTC", "USDT"));
        assert!(ob.sequence.is_none());
    }

    #[test]
    fn test_parse_levels() {
        let raw = vec![
            [serde_json::json!("100.50"), serde_json::json!("1.5")],
            [serde_json::json!(99.00), serde_json::json!(2.0)],
        ];
        let levels = parse_levels(&raw);
        assert_eq!(levels.len(), 2);
        assert_eq!(levels[0].price, dec!(100.50));
        assert_eq!(levels[0].qty, dec!(1.5));
        assert_eq!(levels[1].price, dec!(99.00));
        assert_eq!(levels[1].qty, dec!(2.0));
    }

    #[test]
    fn test_parse_levels_skips_invalid() {
        let raw = vec![
            [serde_json::json!("bad"), serde_json::json!("1.0")],
            [serde_json::json!("50.00"), serde_json::json!("3.0")],
        ];
        let levels = parse_levels(&raw);
        assert_eq!(levels.len(), 1);
        assert_eq!(levels[0].price, dec!(50.00));
    }

    /// Кадры — `/api/v3/market/instruments?category=SPOT` 16.12.2026 (лишние
    /// поля ответа опущены).
    #[test]
    fn test_exchange_info_conversion() {
        let symbols: Vec<BitgetSymbolRaw> = serde_json::from_str(
            r#"[
                {"symbol":"BTCUSDT","category":"SPOT","baseCoin":"BTC","quoteCoin":"USDT","pricePrecision":"2","quantityPrecision":"6","status":"online","minOrderAmount":"1","symbolType":"crypto","isReality":"no"},
                {"symbol":"WEETHUSDT","category":"SPOT","baseCoin":"WEETH","quoteCoin":"USDT","pricePrecision":"2","quantityPrecision":"4","status":"limit_open","minOrderAmount":"1","symbolType":"crypto","isReality":"no"}
            ]"#,
        )
        .unwrap();

        let info = symbols_to_exchange_info(symbols);
        assert_eq!(info.exchange, ExchangeId::BitgetSpot);
        assert_eq!(info.symbols.len(), 2);

        let btc = &info.symbols[0];
        assert_eq!(btc.symbol, Symbol::new("BTC", "USDT"));
        assert_eq!(btc.raw_symbol, "BTCUSDT");
        assert_eq!(btc.status, SymbolStatus::Trading);
        assert_eq!(btc.base_precision, 6);
        assert_eq!(btc.quote_precision, 2);
        assert_eq!(btc.min_notional, Some(dec!(1)));
        assert!(btc.min_qty.is_none());
        assert!(btc.tick_size.is_none());

        let weeth = &info.symbols[1];
        assert_eq!(weeth.status, SymbolStatus::Halted);
    }

    /// Регрессия: токенизированные акции считались `Trading` — коллектор
    /// подписывал 3579 книг, жили 489. Первое правило «весь `areaSymbol =
    /// "yes"` не торгуется» сняло и живые пары `yes` (PI, SOPH, PREOPAI,
    /// USDGO), нужные density; правило v2 «`yes` + база `r` + тикер» было
    /// эвристикой по имени. В V3 акцию отмечает поле `isReality = "yes"`.
    /// Кадры — `/api/v3/market/instruments?category=SPOT` 16.12.2026 (лишние
    /// поля опущены), кроме последнего.
    #[test]
    fn test_tokenized_stocks_are_not_trading() {
        let raw: Vec<BitgetSymbolRaw> = serde_json::from_str(
            r#"[
                {"symbol":"PIUSDT","baseCoin":"PI","quoteCoin":"USDT","pricePrecision":"6","quantityPrecision":"2","status":"online","minOrderAmount":"1","areaSymbol":"yes","symbolType":"crypto","isReality":"no"},
                {"symbol":"SOPHUSDT","baseCoin":"SOPH","quoteCoin":"USDT","pricePrecision":"6","quantityPrecision":"2","status":"online","minOrderAmount":"1","areaSymbol":"yes","symbolType":"crypto","isReality":"no"},
                {"symbol":"PREOPAIUSDT","baseCoin":"preOPAI","quoteCoin":"USDT","pricePrecision":"2","quantityPrecision":"4","status":"online","minOrderAmount":"1","areaSymbol":"yes","symbolType":"stock","isReality":"no"},
                {"symbol":"USDGOUSDT","baseCoin":"USDGO","quoteCoin":"USDT","pricePrecision":"4","quantityPrecision":"4","status":"online","minOrderAmount":"1","areaSymbol":"yes","symbolType":"crypto","isReality":"no"},
                {"symbol":"RCVCOUSDT","baseCoin":"rCVCO","quoteCoin":"USDT","pricePrecision":"2","quantityPrecision":"0","status":"online","minOrderAmount":"10","areaSymbol":"yes","symbolType":"stock","isReality":"yes"},
                {"symbol":"RSPYUSDT","baseCoin":"rSPY","quoteCoin":"USDT","pricePrecision":"2","quantityPrecision":"4","status":"online","minOrderAmount":"10","areaSymbol":"yes","symbolType":"stock","isReality":"yes"},
                {"symbol":"RNVDAUSDT","baseCoin":"rNVDA","quoteCoin":"USDT","pricePrecision":"2","quantityPrecision":"4","status":"online","minOrderAmount":"10","areaSymbol":"yes","symbolType":"stock","isReality":"yes"},
                {"symbol":"TRXUSDT","baseCoin":"TRX","quoteCoin":"USDT","pricePrecision":"5","quantityPrecision":"4","status":"online","minOrderAmount":"1","symbolType":"crypto","isReality":"no"},
                {"symbol":"OLDUSDT","baseCoin":"OLD","quoteCoin":"USDT","pricePrecision":"5","quantityPrecision":"4","status":"online","minOrderAmount":"1"}
            ]"#,
        )
        .unwrap();
        let info = symbols_to_exchange_info(raw);
        let status: Vec<(&str, SymbolStatus)> = info
            .symbols
            .iter()
            .map(|s| (s.raw_symbol.as_str(), s.status))
            .collect();
        use SymbolStatus::{Trading, Unknown};
        assert_eq!(
            status,
            vec![
                ("PIUSDT", Trading),
                ("SOPHUSDT", Trading),
                // `symbolType = "stock"`, но живая (`books` — 753 уровня).
                ("PREOPAIUSDT", Trading),
                ("USDGOUSDT", Trading),
                ("RCVCOUSDT", Unknown),
                ("RSPYUSDT", Unknown),
                ("RNVDAUSDT", Unknown),
                ("TRXUSDT", Trading),
                // Подставной кадр (такой пары нет): без `isReality` торгуется.
                ("OLDUSDT", Trading),
            ]
        );
    }
}
