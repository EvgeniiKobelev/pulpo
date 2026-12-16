use crate::spot::mapper::*;
use base64::Engine;
use gateway_core::*;
use hmac::{Hmac, Mac};
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

const BASE_URL: &str = "https://api.kucoin.com";
const EXCHANGE: ExchangeId = ExchangeId::Kucoin;

/// `KC-API-KEY-VERSION`. Ключ коллектора создан с apiVersion 3, но
/// проверено 14.12.2026: подпись с версией "2" и passphrase, зашифрованным
/// HMAC, такой ключ принимает — полный стакан BTC-USDT вернул 200.
const API_KEY_VERSION: &str = "2";

/// Коды отказа по ключу (дока `docs-new/error-code/spot`, 16.12.2026): нет
/// заголовка ключа, неверный KC-API-TIMESTAMP, ключа нет, неверный
/// passphrase, подпись, IP не в белом списке, нет доступа.
const AUTH_ERROR_CODES: [&str; 7] = [
    "400001", "400002", "400003", "400004", "400005", "400006", "400007",
];

/// Тело ответа KuCoin с ошибкой: `{"code": "...", "msg": "..."}`.
#[derive(Debug, Deserialize)]
struct KucoinErrorBody {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    msg: Option<String>,
}

/// Ключ API: полный стакан (`/api/v3/market/orderbook/level2`) без подписи
/// KuCoin не отдаёт. Debug не выводим — в полях секреты.
struct ApiCredentials {
    key: String,
    secret: String,
    passphrase: String,
}

impl ApiCredentials {
    fn from_config(config: &ExchangeConfig) -> Option<Self> {
        let non_empty =
            |v: &Option<String>| v.as_deref().filter(|s| !s.is_empty()).map(String::from);
        Some(Self {
            key: non_empty(&config.api_key)?,
            secret: non_empty(&config.api_secret)?,
            passphrase: non_empty(&config.passphrase)?,
        })
    }
}

pub struct KucoinRest {
    client: Client,
    base_url: String,
    credentials: Option<ApiCredentials>,
}

impl KucoinRest {
    pub fn new(config: &ExchangeConfig) -> Self {
        let client = Client::builder()
            .timeout(config.rest.timeout)
            .build()
            .expect("failed to build HTTP client");
        Self {
            client,
            base_url: BASE_URL.to_string(),
            credentials: ApiCredentials::from_config(config),
        }
    }

    /// Задан ли ключ: с ним стартовый снимок книги — полный стакан, без
    /// него — публичный `level2_100` (см. [`KucoinRest::full_orderbook`]).
    pub fn has_credentials(&self) -> bool {
        self.credentials.is_some()
    }

    /// Helper: send GET, check HTTP status, deserialize KuCoin response wrapper.
    ///
    /// KuCoin wraps all responses in `{ "code": "200000", "data": ... }`.
    async fn fetch<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        self.send(self.client.get(url)).await
    }

    /// GET приватного эндпоинта с подписью ключа: `path` — путь с query,
    /// как он уходит в URL (query входит в подписываемую строку).
    async fn fetch_signed<T: serde::de::DeserializeOwned>(
        &self,
        credentials: &ApiCredentials,
        path: &str,
    ) -> Result<T> {
        let timestamp = now_ms();
        let sign = sign_request(&credentials.secret, timestamp, "GET", path, "")?;
        let passphrase = hmac_sha256_base64(&credentials.secret, &credentials.passphrase)?;
        let request = self
            .client
            .get(format!("{}{}", self.base_url, path))
            .header("KC-API-KEY", &credentials.key)
            .header("KC-API-SIGN", sign)
            .header("KC-API-TIMESTAMP", timestamp.to_string())
            .header("KC-API-PASSPHRASE", passphrase)
            .header("KC-API-KEY-VERSION", API_KEY_VERSION);
        self.send(request).await
    }

    async fn send<T: serde::de::DeserializeOwned>(&self, request: RequestBuilder) -> Result<T> {
        let resp = request.send().await.map_err(|e| GatewayError::Rest {
            exchange: EXCHANGE,
            message: e.to_string(),
            status: e.status().map(|s| s.as_u16()),
        })?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(http_error(status, &body));
        }

        let wrapper: KucoinResponse<T> =
            resp.json().await.map_err(|e| GatewayError::Parse {
                exchange: EXCHANGE,
                message: e.to_string(),
            })?;

        if wrapper.code != "200000" {
            return Err(GatewayError::Rest {
                exchange: EXCHANGE,
                message: format!("API error code: {}", wrapper.code),
                status: None,
            });
        }

        Ok(wrapper.data)
    }

    /// GET /api/v1/symbols
    pub async fn exchange_info(&self) -> Result<ExchangeInfo> {
        let url = format!("{}/api/v1/symbols", self.base_url);
        let data: Vec<KucoinSymbolRaw> = self.fetch(&url).await?;
        Ok(symbols_to_exchange_info(data))
    }

    /// GET /api/v1/market/orderbook/level2_{depth}?symbol=...
    pub async fn orderbook(&self, symbol: &Symbol, depth: u16) -> Result<OrderBook> {
        let pair = unified_to_kucoin(symbol);
        // KuCoin supports level2_20 and level2_100
        let level = if depth <= 20 { 20 } else { 100 };
        let url = format!(
            "{}/api/v1/market/orderbook/level2_{}?symbol={}",
            self.base_url, level, pair
        );
        let raw: KucoinOrderBookRaw = self.fetch(&url).await?;
        Ok(raw.into_orderbook(symbol.clone()))
    }

    /// GET /api/v3/market/orderbook/level2?symbol=... — полный стакан с
    /// `sequence` для сшивки с `/market/level2`. Только с ключом (вес 3, пул
    /// Spot, право General).
    ///
    /// Без ключа — публичный `level2_100`: его `sequence` сшивается с
    /// дельтами, но верны только стартовые 100 уровней и пришедшие дельтой.
    /// Уровень глубже 100, не менявшийся после старта, при сдвиге цены
    /// окажется в top-100 без объёма — деградация глубины для потребителя
    /// без ключа.
    pub async fn full_orderbook(&self, symbol: &Symbol) -> Result<OrderBook> {
        let Some(credentials) = &self.credentials else {
            return self.orderbook(symbol, 100).await;
        };
        let path = format!(
            "/api/v3/market/orderbook/level2?symbol={}",
            unified_to_kucoin(symbol)
        );
        let raw: KucoinOrderBookRaw = self.fetch_signed(credentials, &path).await?;
        Ok(raw.into_orderbook(symbol.clone()))
    }

    /// GET /api/v1/market/histories?symbol=...
    ///
    /// Returns last 100 trades (KuCoin does not support a limit parameter).
    pub async fn trades(&self, symbol: &Symbol, _limit: u16) -> Result<Vec<Trade>> {
        let pair = unified_to_kucoin(symbol);
        let url = format!(
            "{}/api/v1/market/histories?symbol={}",
            self.base_url, pair
        );
        let data: Vec<KucoinTradeRaw> = self.fetch(&url).await?;
        let sym = symbol.clone();
        Ok(data
            .into_iter()
            .map(|t| t.into_trade(sym.clone()))
            .collect())
    }

    /// GET /api/v1/market/candles?type={interval}&symbol=...
    pub async fn candles(
        &self,
        symbol: &Symbol,
        interval: Interval,
        limit: u16,
    ) -> Result<Vec<Candle>> {
        let pair = unified_to_kucoin(symbol);
        let kucoin_interval = interval_to_kucoin(interval);
        let url = format!(
            "{}/api/v1/market/candles?type={}&symbol={}",
            self.base_url, kucoin_interval, pair
        );
        let data: Vec<Vec<String>> = self.fetch(&url).await?;
        let sym = symbol.clone();
        let limit = limit as usize;
        let candles: Vec<Candle> = data
            .iter()
            .take(limit.min(1500))
            .filter_map(|row| parse_kline_row(row, sym.clone()))
            .collect();
        Ok(candles)
    }

    /// GET /api/v1/market/stats?symbol=...
    pub async fn ticker(&self, symbol: &Symbol) -> Result<Ticker> {
        let pair = unified_to_kucoin(symbol);
        let url = format!(
            "{}/api/v1/market/stats?symbol={}",
            self.base_url, pair
        );
        let data: KucoinTickerStatsRaw = self.fetch(&url).await?;
        Ok(data.into_ticker(symbol.clone()))
    }

    /// GET /api/v1/market/allTickers
    pub async fn all_tickers(&self) -> Result<Vec<Ticker>> {
        let url = format!("{}/api/v1/market/allTickers", self.base_url);
        let data: KucoinAllTickersResponse = self.fetch(&url).await?;
        let ts = data.time.unwrap_or(0);
        Ok(data
            .ticker
            .into_iter()
            .map(|t| t.into_ticker(ts))
            .collect())
    }

    /// POST /api/v1/bullet-public — get WS connection token and endpoint.
    pub async fn bullet_public(&self) -> Result<KucoinBulletResponse> {
        let url = format!("{}/api/v1/bullet-public", self.base_url);
        let resp = self.client.post(&url).send().await.map_err(|e| {
            GatewayError::Rest {
                exchange: EXCHANGE,
                message: e.to_string(),
                status: e.status().map(|s| s.as_u16()),
            }
        })?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(GatewayError::Rest {
                exchange: EXCHANGE,
                message: format!("bullet-public HTTP {status}: {body}"),
                status: Some(status),
            });
        }

        let wrapper: KucoinResponse<KucoinBulletResponse> =
            resp.json().await.map_err(|e| GatewayError::Parse {
                exchange: EXCHANGE,
                message: e.to_string(),
            })?;

        if wrapper.code != "200000" {
            return Err(GatewayError::Rest {
                exchange: EXCHANGE,
                message: format!("bullet-public API error: {}", wrapper.code),
                status: None,
            });
        }

        Ok(wrapper.data)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// `base64(HMAC-SHA256(secret, msg))` — подпись запроса и шифрование
/// passphrase у KuCoin.
fn hmac_sha256_base64(secret: &str, msg: &str) -> Result<String> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|e| GatewayError::Auth {
            exchange: EXCHANGE,
            message: format!("hmac key: {e}"),
        })?;
    mac.update(msg.as_bytes());
    Ok(base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes()))
}

/// `KC-API-SIGN`: подписывается `timestamp + METHOD + путь с query + тело`;
/// query — как в URL, без перекодирования, у GET тело пустое.
fn sign_request(
    secret: &str,
    timestamp_ms: u64,
    method: &str,
    path_with_query: &str,
    body: &str,
) -> Result<String> {
    hmac_sha256_base64(
        secret,
        &format!("{timestamp_ms}{method}{path_with_query}{body}"),
    )
}

/// Ошибка ответа не-2xx. Отказ по ключу (HTTP 401/403 или код из
/// `AUTH_ERROR_CODES`) — `GatewayError::Auth` с кодом: шард стакана по нему
/// откатывается на публичный снимок. 429, 5xx и прочее — `Rest` со статусом.
fn http_error(status: u16, body: &str) -> GatewayError {
    let parsed: Option<KucoinErrorBody> = serde_json::from_str(body).ok();
    let code = parsed.as_ref().and_then(|b| b.code.as_deref());
    let key_rejected =
        matches!(status, 401 | 403) || code.is_some_and(|c| AUTH_ERROR_CODES.contains(&c));
    if key_rejected {
        let msg = parsed.as_ref().and_then(|b| b.msg.as_deref()).unwrap_or("");
        return GatewayError::Auth {
            exchange: EXCHANGE,
            message: format!("code {}, HTTP {status}: {msg}", code.unwrap_or("-")),
        };
    }
    GatewayError::Rest {
        exchange: EXCHANGE,
        message: format!("HTTP {status}: {body}"),
        status: Some(status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Отказ ключа — `Auth` с кодом: 401 с `400003` (ответ на фиктивный ключ,
    /// вживую 16.12.2026) и `400006` (IP) при HTTP 400. 429 и 5xx — `Rest`.
    #[test]
    fn http_error_classifies_key_rejection() {
        let seen = http_error(
            401,
            r#"{"code":"400003","msg":"The API key does not exist or site mismatch."}"#,
        );
        assert!(
            matches!(&seen, GatewayError::Auth { message, .. } if message.starts_with("code 400003, HTTP 401")),
            "{seen:?}"
        );
        let ip = http_error(
            400,
            r#"{"code":"400006","msg":"The requested ip address is not on the api whitelist"}"#,
        );
        assert!(matches!(ip, GatewayError::Auth { .. }));
        assert!(matches!(
            http_error(429, r#"{"code":"429000","msg":"Too Many Requests"}"#),
            GatewayError::Rest {
                status: Some(429),
                ..
            }
        ));
        assert!(matches!(
            http_error(502, "<html>Bad Gateway</html>"),
            GatewayError::Rest {
                status: Some(502),
                ..
            }
        ));
    }

    /// Эталон посчитан openssl:
    /// `printf '%s' "$msg" | openssl dgst -sha256 -hmac test-secret -binary | base64`.
    #[test]
    fn sign_request_matches_openssl() {
        let sign = sign_request(
            "test-secret",
            1797420000000,
            "GET",
            "/api/v3/market/orderbook/level2?symbol=BTC-USDT",
            "",
        )
        .unwrap();
        assert_eq!(sign, "QqruoEa6a81pwBSBETzyXClXcc0oD68irh6V2Vd5vVA=");

        let passphrase = hmac_sha256_base64("test-secret", "test-pass").unwrap();
        assert_eq!(passphrase, "+KGfNXdTCAFagUD1lg/kgwlqIgMFeba97YWwVk6avzw=");
    }

    #[test]
    fn credentials_need_all_three_fields() {
        let mut config = ExchangeConfig {
            api_key: Some("k".into()),
            api_secret: Some("s".into()),
            passphrase: Some("p".into()),
            ..Default::default()
        };
        assert!(KucoinRest::new(&config).has_credentials());
        config.passphrase = Some(String::new());
        assert!(!KucoinRest::new(&config).has_credentials());
        assert!(!KucoinRest::new(&ExchangeConfig::default()).has_credentials());
    }
}
