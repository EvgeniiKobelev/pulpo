use crate::spot::mapper::*;
use gateway_core::*;
use reqwest::Client;

const BASE_URL: &str = "https://api.bitget.com";

pub struct BitgetRest {
    client: Client,
    base_url: String,
}

impl BitgetRest {
    pub fn new(config: &ExchangeConfig) -> Self {
        let client = Client::builder()
            .timeout(config.rest.timeout)
            .build()
            .expect("failed to build HTTP client");
        Self {
            client,
            base_url: BASE_URL.to_string(),
        }
    }

    /// Helper to handle the Bitget response wrapper.
    ///
    /// Bitget responses (v2 and V3) are wrapped in `{"code":"00000","msg":"success","data":{...}}`.
    /// We check the HTTP status first, then parse the wrapper, then check `code == "00000"`.
    async fn fetch<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| GatewayError::Rest {
                exchange: ExchangeId::BitgetSpot,
                message: e.to_string(),
                status: None,
            })?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(GatewayError::Rest {
                exchange: ExchangeId::BitgetSpot,
                message: body,
                status: Some(status),
            });
        }

        let wrapper: BitgetResponse<T> = resp.json().await.map_err(|e| GatewayError::Parse {
            exchange: ExchangeId::BitgetSpot,
            message: e.to_string(),
        })?;

        if wrapper.code != "00000" {
            return Err(GatewayError::Rest {
                exchange: ExchangeId::BitgetSpot,
                message: format!("code={}: {}", wrapper.code, wrapper.msg),
                status: None,
            });
        }

        Ok(wrapper.data)
    }

    /// GET /api/v3/market/instruments?category=SPOT
    pub async fn exchange_info(&self) -> Result<ExchangeInfo> {
        let url = format!("{}/api/v3/market/instruments?category=SPOT", self.base_url);
        let result: Vec<BitgetSymbolRaw> = self.fetch(&url).await?;
        Ok(symbols_to_exchange_info(result))
    }

    /// GET /api/v3/market/orderbook?category=SPOT&symbol={}&limit={}
    ///
    /// Bitget V3 limit max is 1000 (more — error `40020`).
    pub async fn orderbook(&self, symbol: &Symbol, depth: u16) -> Result<OrderBook> {
        let depth = depth.min(1000);
        let raw = unified_to_bitget(symbol);
        let url = format!(
            "{}/api/v3/market/orderbook?category=SPOT&symbol={}&limit={}",
            self.base_url, raw, depth
        );
        let result: BitgetOrderBookData = self.fetch(&url).await?;
        Ok(result.into_orderbook(symbol.clone()))
    }

    /// GET /api/v3/market/fills?category=SPOT&symbol={}&limit={}
    ///
    /// Bitget V3 limit max is 100 (more — error `40020`).
    pub async fn trades(&self, symbol: &Symbol, limit: u16) -> Result<Vec<Trade>> {
        let limit = limit.min(100);
        let raw = unified_to_bitget(symbol);
        let url = format!(
            "{}/api/v3/market/fills?category=SPOT&symbol={}&limit={}",
            self.base_url, raw, limit
        );
        let result: Vec<BitgetTradeRaw> = self.fetch(&url).await?;
        Ok(result
            .into_iter()
            .map(|t| t.into_trade(symbol.clone()))
            .collect())
    }

    /// GET /api/v3/market/candles?category=SPOT&symbol={}&interval={}&limit={}
    ///
    /// Bitget V3 limit max is 1000 (more — error `40020`).
    pub async fn candles(
        &self,
        symbol: &Symbol,
        interval: Interval,
        limit: u16,
    ) -> Result<Vec<Candle>> {
        let limit = limit.min(1000);
        let raw = unified_to_bitget(symbol);
        let url = format!(
            "{}/api/v3/market/candles?category=SPOT&symbol={}&interval={}&limit={}",
            self.base_url,
            raw,
            interval_to_bitget_v3(interval),
            limit
        );
        let result: Vec<Vec<String>> = self.fetch(&url).await?;
        Ok(parse_kline_rows(&result, symbol))
    }

    /// GET /api/v3/market/tickers?category=SPOT&symbol={}
    pub async fn ticker(&self, symbol: &Symbol) -> Result<Ticker> {
        let raw = unified_to_bitget(symbol);
        let url = format!(
            "{}/api/v3/market/tickers?category=SPOT&symbol={}",
            self.base_url, raw
        );
        let result: Vec<BitgetTickerRaw> = self.fetch(&url).await?;
        result
            .into_iter()
            .next()
            .map(|t| t.into_ticker())
            .ok_or_else(|| GatewayError::SymbolNotFound {
                exchange: ExchangeId::BitgetSpot,
                symbol: symbol.to_string(),
            })
    }

    /// GET /api/v3/market/tickers?category=SPOT
    pub async fn all_tickers(&self) -> Result<Vec<Ticker>> {
        let url = format!("{}/api/v3/market/tickers?category=SPOT", self.base_url);
        let result: Vec<BitgetTickerRaw> = self.fetch(&url).await?;
        Ok(result.into_iter().map(|t| t.into_ticker()).collect())
    }
}
