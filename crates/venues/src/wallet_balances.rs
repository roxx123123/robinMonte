//! Read-only funding information for strategy telemetry. No signing or sends.
//! Contract layouts follow the venue SDKs; amounts stay decimal strings.
use crate::crystal::definition::get_market;
use crate::evm::{
    EvmError,
    abi::{Word, address_word, encode_call, uint_word},
    hex::{address_hex, parse_address},
    market_definition::{self, NATIVE_DECIMALS, NATIVE_SYMBOL, decode_string},
    rpc::JsonRpc,
};
use crate::perpl::definition::{
    EXCHANGE_INFO_COLLATERAL_DECIMALS, EXCHANGE_INFO_COLLATERAL_TOKEN, GET_EXCHANGE_INFO,
    GET_PERPETUAL_INFO, decode_perpetual_info,
};
use num_bigint::{BigInt, BigUint, Sign};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WalletBalance {
    pub asset: String,
    pub amount: String,
    pub kind: String,
}

#[derive(Clone)]
pub enum BalanceSource {
    Kuru2 {
        market: String,
        account_id: Option<u64>,
    },
    Crystal {
        market: String,
        router: String,
        deposited: bool,
    },
    Perpl {
        exchange: String,
        market_id: u64,
        instrument: String,
    },
    Clmm(crate::clmm::balances::ClmmBalanceSource),
    HelloTrade {
        api_url: String,
        native_id: String,
    },
    Hyperliquid {
        info_url: String,
        coin: String,
    },
    /// Spot balances read from Kraken's private `Balance` endpoint (`assetVersion=1`).
    Kraken {
        rest_url: String,
        base: String,
        quote: String,
        creds: crate::kraken::KrakenCredentials,
    },
    /// The owner is the account index.
    Lighter {
        rest_url: String,
        market_index: i64,
        instrument: String,
    },
    /// The owner is the OKX API key label.
    Okx {
        rest_url: String,
        inst_id: String,
        credentials: crate::okx::OkxCredentials,
    },
    /// Spot (`/api/v3/account`) or USD-M perpetual (`/fapi/v2/account`), signed
    /// with the strategy's Binance API key and secret.
    Binance {
        rest_url: String,
        category: crate::binance::Category,
        symbol: String,
        base: String,
        quote: String,
        api_key: String,
        api_secret: String,
    },
    Aster {
        symbol: String,
        signer: String,
        private_key: String,
    },
    Bybit {
        rest_url: String,
        category: crate::bybit::Category,
        symbol: String,
        base: String,
        quote: String,
        api_key: String,
        api_secret: String,
    },
    /// Coinbase Advanced Trade spot account (authenticated via CDP JWT).
    Coinbase {
        rest_url: String,
        base_currency: String,
        quote_currency: String,
        signer: crate::coinbase::CoinbaseSigner,
    },
}

/// Reads use a separate client and a bounded timeout.
pub struct BalanceReader {
    rpc: Option<JsonRpc>,
    source: BalanceSource,
    owner: String,
}

type Result<T> = std::result::Result<T, EvmError>;

impl BalanceReader {
    pub fn new(source: BalanceSource, owner: String, rpc_url: Option<String>) -> Result<Self> {
        match &source {
            BalanceSource::Lighter { .. } => {
                owner
                    .parse::<i64>()
                    .map_err(|_| EvmError::new("Lighter account index invalid"))?;
            }
            BalanceSource::Kraken { .. } => {
                if owner.trim().is_empty() {
                    return Err(EvmError::new("Kraken account identifier is empty"));
                }
            }
            BalanceSource::Okx { .. } => {
                if owner.trim().is_empty() {
                    return Err(EvmError::new("OKX account label empty"));
                }
            }
            BalanceSource::Binance { .. } | BalanceSource::Bybit { .. } => {}
            BalanceSource::Coinbase { .. } => {
                if owner.trim().is_empty() {
                    return Err(EvmError::new("Coinbase API key name is empty"));
                }
            }
            _ => {
                parse_address(&owner)?;
            }
        }
        let rpc = rpc_url
            .map(|url| JsonRpc::new(url, Some(Duration::from_secs(5))))
            .transpose()?;
        Ok(Self { rpc, source, owner })
    }

    pub fn read_telemetry(&self) -> Result<Vec<WalletBalance>> {
        if let BalanceSource::Aster { symbol, signer, private_key } = &self.source {
            return crate::aster::read_balances(&self.owner, signer, private_key, symbol, true).map_err(EvmError::new);
        }
        self.read()
    }

    pub fn read(&self) -> Result<Vec<WalletBalance>> {
        if let BalanceSource::HelloTrade { api_url, native_id } = &self.source {
            let response: Value = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .and_then(|client| {
                    client
                        .get(format!("{}/account_summary", api_url.trim_end_matches('/')))
                        .query(&[("wallet", &self.owner)])
                        .send()
                })
                .and_then(reqwest::blocking::Response::error_for_status)
                .and_then(reqwest::blocking::Response::json)
                .map_err(|e| {
                    EvmError::new(format!("HelloTrade balance request: {}", e.without_url()))
                })?;
            return hello_balances(&response, native_id);
        }
        if let BalanceSource::Hyperliquid { info_url, coin } = &self.source {
            let response: Value = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .and_then(|client| {
                    client
                        .post(info_url)
                        .json(
                            &serde_json::json!({"type": "clearinghouseState", "user": self.owner}),
                        )
                        .send()
                })
                .and_then(reqwest::blocking::Response::error_for_status)
                .and_then(reqwest::blocking::Response::json)
                .map_err(|e| {
                    EvmError::new(format!("Hyperliquid balance request: {}", e.without_url()))
                })?;
            return hyperliquid_balances(&response, coin);
        }
        if let BalanceSource::Kraken {
            rest_url,
            base,
            quote,
            creds,
        } = &self.source
        {
            let (base_amount, quote_amount) =
                crate::kraken::read_balances_blocking(rest_url, creds, base, quote)
                    .map_err(EvmError::new)?;
            return Ok(vec![
                WalletBalance {
                    asset: base.clone(),
                    amount: base_amount,
                    kind: "deposited".into(),
                },
                WalletBalance {
                    asset: quote.clone(),
                    amount: quote_amount,
                    kind: "deposited".into(),
                },
            ]);
        }
        if let BalanceSource::Lighter {
            rest_url,
            market_index,
            instrument,
        } = &self.source
        {
            let response: Value = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .and_then(|client| {
                    client
                        .get(format!("{}/api/v1/account", rest_url.trim_end_matches('/')))
                        .query(&[("by", "index"), ("value", self.owner.as_str())])
                        .send()
                })
                .and_then(reqwest::blocking::Response::error_for_status)
                .and_then(reqwest::blocking::Response::json)
                .map_err(|e| {
                    EvmError::new(format!("Lighter balance request: {}", e.without_url()))
                })?;
            return lighter_balances(&response, *market_index, instrument);
        }
        if let BalanceSource::Okx {
            rest_url,
            inst_id,
            credentials,
        } = &self.source
        {
            return read_okx_balances(rest_url, inst_id, credentials);
        }
        if let BalanceSource::Binance {
            rest_url,
            category,
            symbol,
            base,
            quote,
            api_key,
            api_secret,
        } = &self.source
        {
            let signer = crate::binance::signing::BinanceSigner::new(
                api_key.clone(),
                api_secret.clone(),
            )
            .map_err(EvmError::new)?;
            let timestamp_ms = crate::worker::now_timestamp_ns() / 1_000_000;
            let query = signer.signed_query(&[], timestamp_ms);
            let path = match category {
                crate::binance::Category::Spot => "/api/v3/account",
                crate::binance::Category::Perp => "/fapi/v2/account",
            };
            let url = format!("{}{path}?{query}", rest_url.trim_end_matches('/'));
            let response: Value = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .and_then(|client| {
                    client
                        .get(&url)
                        .header("X-MBX-APIKEY", signer.api_key())
                        .send()
                })
                .and_then(reqwest::blocking::Response::error_for_status)
                .and_then(reqwest::blocking::Response::json)
                .map_err(|e| {
                    EvmError::new(format!("Binance balance request: {}", e.without_url()))
                })?;
            return match category {
                crate::binance::Category::Spot => binance_spot_balances(&response, base, quote),
                crate::binance::Category::Perp => {
                    binance_perp_balances(&response, symbol, base, quote)
                }
            };
        }
        if let BalanceSource::Aster { symbol, signer, private_key } = &self.source {
            return crate::aster::read_balances(&self.owner, signer, private_key, symbol, false).map_err(EvmError::new);
        }
        if let BalanceSource::Bybit {
            rest_url,
            category,
            symbol,
            base,
            quote,
            api_key,
            api_secret,
        } = &self.source
        {
            return read_bybit_balances(rest_url, *category, symbol, base, quote, api_key, api_secret);
        }
        if let BalanceSource::Coinbase {
            rest_url,
            base_currency,
            quote_currency,
            signer,
        } = &self.source
        {
            let (base, quote) = crate::coinbase::fetch_spot_balances_blocking(
                rest_url,
                base_currency,
                quote_currency,
                signer,
            )
            .map_err(EvmError::new)?;
            return Ok(vec![
                WalletBalance {
                    asset: base_currency.clone(),
                    amount: base.to_string(),
                    kind: "deposited".to_owned(),
                },
                WalletBalance {
                    asset: quote_currency.clone(),
                    amount: quote.to_string(),
                    kind: "deposited".to_owned(),
                },
            ]);
        }
        self.rpc
            .as_ref()
            .ok_or_else(|| EvmError::new("Balance RPC is not configured"))?;
        let owner = address_word(&parse_address(&self.owner)?);
        match &self.source {
            BalanceSource::Kuru2 { market, account_id } => {
                let core = self.address(market, "accountCore()")?;
                let account = match account_id {
                    Some(id) => uint_word((*id).into()),
                    None => word(&self.call(&core, "rootAccountIdOf(address)", &[owner])?, 0)?
                        .try_into()
                        .unwrap(),
                };
                let mut balances = Vec::new();
                for name in ["baseToken()", "quoteToken()"] {
                    let token = self.address(market, name)?;
                    let args = [account, address_word(&parse_address(&token)?)];
                    let free = self.call(&core, "getBalance(uint40,address)", &args)?;
                    // getBalance is the free balance; reserved funds remain deposited.
                    let reserved =
                        self.call(&core, "getSpotReservedBalance(uint40,address)", &args)?;
                    let total = BigUint::from_bytes_be(word(&free, 0)?)
                        + BigUint::from_bytes_be(word(&reserved, 0)?);
                    balances.push(self.token_amount(&token, total, "deposited")?);
                }
                Ok(balances)
            }
            BalanceSource::Crystal {
                market,
                router,
                deposited,
            } => {
                let params = self.call(
                    router,
                    get_market::SIGNATURE,
                    &[address_word(&parse_address(market)?)],
                )?;
                let mut balances = Vec::new();
                for index in [get_market::BASE_TOKEN, get_market::QUOTE_TOKEN] {
                    let token = word_address(&params, index)?;
                    let raw = if *deposited {
                        self.call(
                            router,
                            "getDepositedBalance(address,address)",
                            &[owner, address_word(&parse_address(&token)?)],
                        )?
                    } else {
                        self.call(&token, "balanceOf(address)", &[owner])?
                    };
                    balances.push(self.token_balance(
                        &token,
                        &raw,
                        if *deposited { "deposited" } else { "wallet" },
                    )?);
                }
                Ok(balances)
            }
            BalanceSource::Clmm(clmm) => {
                let rpc = self
                    .rpc
                    .as_ref()
                    .ok_or_else(|| EvmError::new("CLMM balance reader requires RPC URL"))?;
                crate::clmm::balances::read_clmm_executor_balances(rpc, clmm)
            }
            BalanceSource::Perpl {
                exchange,
                market_id,
                instrument,
            } => {
                let account = self.call(exchange, "getAccountByAddr(address)", &[owner])?;
                let account_id: Word = word(&account, 0)?.try_into().unwrap();
                let info = self.call(exchange, GET_EXCHANGE_INFO, &[])?;
                let token = word_address(&info, EXCHANGE_INFO_COLLATERAL_TOKEN)?;
                let decimals = small_uint(word(&info, EXCHANGE_INFO_COLLATERAL_DECIMALS)?)?;
                let mut collateral = BigUint::from_bytes_be(word(&account, 1)?);
                let mut position = None;
                // AccountInfo carries the position bitmap in four static ABI words.
                for id in position_ids(&account)? {
                    let data = self.call(
                        exchange,
                        "getPosition(uint256,uint256)",
                        &[uint_word(id.into()), account_id],
                    )?;
                    collateral += BigUint::from_bytes_be(word(&data, 4)?);
                    if id == *market_id {
                        position = Some(data);
                    }
                }
                let params = self.call(
                    exchange,
                    GET_PERPETUAL_INFO,
                    &[uint_word((*market_id).into())],
                )?;
                let lot_decimals = decode_perpetual_info(&params)
                    .map_err(|error| {
                        EvmError::new(format!("Invalid perpetual parameters: {error}"))
                    })?
                    .lot_decimals;
                let (size, negative) = match position {
                    Some(data) => (
                        BigUint::from_bytes_be(word(&data, 6)?),
                        small_uint(word(&data, 3)?)? == 1,
                    ),
                    None => (BigUint::from(0u8), false),
                };
                let amount = decimal_amount(size, lot_decimals)?;
                let base = crate::market_rest::instrument_symbol(instrument)
                    .split("AUSDP")
                    .next()
                    .unwrap_or(instrument.as_str())
                    .to_owned();
                Ok(vec![
                    WalletBalance {
                        asset: self.symbol(&token)?,
                        amount: decimal_amount(collateral, decimals)?,
                        kind: "deposited collateral".into(),
                    },
                    WalletBalance {
                        asset: base,
                        amount: if negative && amount != "0" {
                            format!("-{amount}")
                        } else {
                            amount
                        },
                        kind: "position".into(),
                    },
                ])
            }
            BalanceSource::HelloTrade { .. }
            | BalanceSource::Hyperliquid { .. }
            | BalanceSource::Kraken { .. }
            | BalanceSource::Lighter { .. }
            | BalanceSource::Okx { .. }
            | BalanceSource::Binance { .. }
            | BalanceSource::Aster { .. }
            | BalanceSource::Bybit { .. }
            | BalanceSource::Coinbase { .. } => {
                unreachable!("read over HTTP above")
            }
        }
    }

    /// MON held directly by the account, which pays gas; `None` for venues
    /// that send no transactions (HelloTrade, Hyperliquid, Lighter).
    pub fn native_balance(&self) -> Result<Option<String>> {
        let Some(rpc) = &self.rpc else {
            return Ok(None);
        };
        let wei = rpc.hex_u128("eth_getBalance", serde_json::json!([self.owner, "latest"]))?;
        decimal_amount(BigUint::from(wei), NATIVE_DECIMALS).map(Some)
    }

    fn call(&self, contract: &str, signature: &str, args: &[Word]) -> Result<Vec<u8>> {
        self.rpc
            .as_ref()
            .ok_or_else(|| EvmError::new("Balance RPC is not configured"))?
            .eth_call(contract, &encode_call(signature, args))
    }
    fn address(&self, contract: &str, signature: &str) -> Result<String> {
        word_address(&self.call(contract, signature, &[])?, 0)
    }
    fn symbol(&self, token: &str) -> Result<String> {
        if parse_address(token)? == [0; 20] {
            return Ok(NATIVE_SYMBOL.into());
        }
        decode_string(&self.call(token, "symbol()", &[])?)
            .map_err(|error| EvmError::new(format!("Invalid token symbol: {error}")))
    }
    fn token_balance(&self, token: &str, raw: &[u8], kind: &str) -> Result<WalletBalance> {
        self.token_amount(token, BigUint::from_bytes_be(word(raw, 0)?), kind)
    }
    fn token_amount(&self, token: &str, raw: BigUint, kind: &str) -> Result<WalletBalance> {
        let decimals = if parse_address(token)? == [0; 20] {
            NATIVE_DECIMALS
        } else {
            small_uint(word(&self.call(token, "decimals()", &[])?, 0)?)?
        };
        Ok(WalletBalance {
            asset: self.symbol(token)?,
            amount: decimal_amount(raw, decimals)?,
            kind: kind.into(),
        })
    }
}

fn word(bytes: &[u8], index: usize) -> Result<&[u8]> {
    bytes
        .get(index * 32..(index + 1) * 32)
        .ok_or_else(|| EvmError::new("Balance response ABI mismatch"))
}
fn word_address(bytes: &[u8], index: usize) -> Result<String> {
    market_definition::word_address(bytes, index, "address")
        .map(|address| address_hex(&address))
        .map_err(|error| EvmError::new(format!("Balance response {error}")))
}
fn small_uint(word: &[u8]) -> Result<u32> {
    if word.len() != 32 || word[..28].iter().any(|b| *b != 0) {
        return Err(EvmError::new("Balance response integer out of range"));
    }
    Ok(u32::from_be_bytes(word[28..].try_into().unwrap()))
}
fn decimal_amount(raw: BigUint, decimals: u32) -> Result<String> {
    if decimals > 36 {
        return Err(EvmError::new("Token decimals out of range"));
    }
    Ok(crate::units::format_biguint_decimal(&raw, decimals))
}
fn position_ids(account: &[u8]) -> Result<Vec<u64>> {
    let mut ids = Vec::new();
    for (bank, offset, count) in [(5, 0, 253), (6, 253, 256), (7, 509, 256), (8, 765, 256)] {
        let bytes = word(account, bank)?;
        for bit in 0..count {
            if bytes[31 - bit / 8] & (1 << (bit % 8)) != 0 {
                ids.push((offset + bit) as u64);
            }
        }
    }
    Ok(ids)
}
// Use fixed-point arithmetic when adding positions from separate margin accounts.
fn decimal_units(text: &str) -> Result<BigInt> {
    let unsigned = text
        .strip_prefix('-')
        .or_else(|| text.strip_prefix('+'))
        .unwrap_or(text);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    if whole.is_empty()
        || fraction.len() > 36
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(EvmError::new("position size invalid"));
    }
    let digits = format!("{whole}{fraction:0<36}");
    let amount = BigInt::parse_bytes(digits.as_bytes(), 10)
        .ok_or_else(|| EvmError::new("position size invalid"))?;
    Ok(if text.starts_with('-') {
        -amount
    } else {
        amount
    })
}
fn hello_balances(response: &Value, native_id: &str) -> Result<Vec<WalletBalance>> {
    let numeric = |value: &Value| -> Result<String> {
        let text = value
            .as_str()
            .ok_or_else(|| EvmError::new("HelloTrade balance missing"))?;
        if !text.parse::<f64>().is_ok_and(f64::is_finite) {
            return Err(EvmError::new("HelloTrade balance invalid"));
        }
        Ok(text.into())
    };
    let positions = response["assetPositions"]
        .as_array()
        .ok_or_else(|| EvmError::new("HelloTrade positions missing"))?;
    let mut size = BigInt::from(0);
    for position in positions.iter().filter(|p| p["instrument"] == native_id) {
        size += decimal_units(&numeric(&position["szi"])?)?;
    }
    Ok(vec![
        WalletBalance {
            asset: "USDC".into(),
            amount: numeric(&response["marginSummary"]["totalRawUsd"])?,
            kind: "deposited collateral".into(),
        },
        WalletBalance {
            asset: native_id.into(),
            amount: {
                let amount = decimal_amount(size.magnitude().clone(), 36)?;
                if size.sign() == Sign::Minus {
                    format!("-{amount}")
                } else {
                    amount
                }
            },
            kind: "position".into(),
        },
    ])
}

/// A Lighter `account`: its USDC collateral, and market `market_index`'s
/// signed position (a `sign` and a magnitude), named for its symbol.
fn lighter_balances(
    response: &Value,
    market_index: i64,
    instrument: &str,
) -> Result<Vec<WalletBalance>> {
    let account = response["accounts"]
        .as_array()
        .and_then(|accounts| accounts.first())
        .ok_or_else(|| EvmError::new("Lighter account missing"))?;
    let collateral = account["collateral"]
        .as_str()
        .filter(|text| text.parse::<f64>().is_ok_and(f64::is_finite))
        .ok_or_else(|| EvmError::new("Lighter collateral invalid"))?;
    let positions = account["positions"]
        .as_array()
        .ok_or_else(|| EvmError::new("Lighter positions missing"))?;
    let mut size = BigInt::from(0);
    let mut asset = instrument.to_owned();
    for position in positions {
        if position["market_id"].as_i64() != Some(market_index) {
            continue;
        }
        if let Some(symbol) = position["symbol"].as_str() {
            asset = symbol.to_owned();
        }
        let magnitude = position["position"]
            .as_str()
            .ok_or_else(|| EvmError::new("Lighter position invalid"))?;
        let magnitude = decimal_units(magnitude.trim_start_matches('-'))?;
        size += if position["sign"].as_i64() == Some(-1) {
            -magnitude
        } else {
            magnitude
        };
    }
    let amount = decimal_amount(size.magnitude().clone(), 36)?;
    Ok(vec![
        WalletBalance {
            asset: "USDC".into(),
            amount: collateral.to_owned(),
            kind: "deposited collateral".into(),
        },
        WalletBalance {
            asset,
            amount: if size.sign() == Sign::Minus {
                format!("-{amount}")
            } else {
                amount
            },
            kind: "position".into(),
        },
    ])
}

/// Read OKX balances (spot: base and quote `cashBal` falling back to `eq`;
/// perp: settlement collateral `cashBal`/`eq` and signed base position
/// `pos * ctVal`).
fn read_okx_balances(
    rest_url: &str,
    inst_id: &str,
    credentials: &crate::okx::OkxCredentials,
) -> Result<Vec<WalletBalance>> {
    let base_url = rest_url.trim_end_matches('/');
    let kind = crate::okx::MarketKind::of(inst_id);
    let pair = inst_id.strip_suffix("-SWAP").unwrap_or(inst_id);
    let (base, quote) = pair
        .split_once('-')
        .ok_or_else(|| EvmError::new(format!("OKX inst_id {inst_id:?} has no base-quote pair")))?;
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| EvmError::new(format!("OKX HTTP client: {e}")))?;

    let get_signed = |path: &str, what: &str| -> Result<Value> {
        let ts = crate::okx::signing::rest_timestamp_now();
        let headers = credentials.rest_headers(&ts, "GET", path, "");
        let mut req = client.get(format!("{base_url}{path}"));
        for (name, value) in headers {
            req = req.header(name, value);
        }
        let body: Value = req
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .and_then(reqwest::blocking::Response::json)
            .map_err(|e| EvmError::new(format!("OKX {what}: {}", e.without_url())))?;
        if body["code"].as_str() != Some("0") {
            return Err(EvmError::new(format!(
                "OKX {what} refused ({}): {}",
                body["code"].as_str().unwrap_or(""),
                body["msg"].as_str().unwrap_or("")
            )));
        }
        Ok(body)
    };

    match kind {
        crate::okx::MarketKind::Spot => {
            let bal = get_signed(
                &format!("/api/v5/account/balance?ccy={base},{quote}"),
                "balance",
            )?;
            Ok(parse_okx_spot_balances(&bal, base, quote))
        }
        crate::okx::MarketKind::Perp => {
            let mut inst_req = client.get(format!(
                "{base_url}/api/v5/public/instruments?instType=SWAP&instId={inst_id}"
            ));
            if credentials.simulated {
                inst_req = inst_req.header("x-simulated-trading", "1");
            }
            let inst_resp: Value = inst_req
                .send()
                .and_then(reqwest::blocking::Response::error_for_status)
                .and_then(reqwest::blocking::Response::json)
                .map_err(|e| EvmError::new(format!("OKX instrument lookup: {}", e.without_url())))?;
            let ct_val = inst_resp["data"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|row| row["ctVal"].as_str())
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0)
                .ok_or_else(|| EvmError::new(format!("OKX {inst_id} missing valid ctVal")))?;

            let bal = get_signed(&format!("/api/v5/account/balance?ccy={quote}"), "balance")?;
            let pos_resp = get_signed(
                &format!("/api/v5/account/positions?instId={inst_id}"),
                "positions",
            )?;
            parse_okx_perp_balances(&bal, &pos_resp, inst_id, base, quote, ct_val)
        }
    }
}

fn parse_okx_spot_balances(bal: &Value, base: &str, quote: &str) -> Vec<WalletBalance> {
    let ccy = |code: &str| {
        crate::okx::extract_ccy_balance(bal, code)
            .unwrap_or("0")
            .to_owned()
    };
    vec![
        WalletBalance {
            asset: base.to_owned(),
            amount: ccy(base),
            kind: "deposited".into(),
        },
        WalletBalance {
            asset: quote.to_owned(),
            amount: ccy(quote),
            kind: "deposited".into(),
        },
    ]
}

fn parse_okx_perp_balances(
    bal: &Value,
    pos_resp: &Value,
    inst_id: &str,
    base: &str,
    quote: &str,
    ct_val: f64,
) -> Result<Vec<WalletBalance>> {
    let mut contracts = 0.0_f64;
    if let Some(rows) = pos_resp["data"].as_array() {
        for row in rows {
            if row["instId"].as_str() != Some(inst_id) {
                continue;
            }
            let pos_str = row["pos"].as_str().map(str::trim).unwrap_or("");
            if pos_str.is_empty() {
                continue;
            }
            let p = pos_str
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| EvmError::new("OKX position invalid"))?;
            contracts += p;
        }
    }
    let base_pos = contracts * ct_val;
    let collateral = crate::okx::extract_ccy_balance(bal, quote)
        .unwrap_or("0")
        .to_owned();
    Ok(vec![
        WalletBalance {
            asset: quote.to_owned(),
            amount: collateral,
            kind: "deposited collateral".into(),
        },
        WalletBalance {
            asset: base.to_owned(),
            amount: format!("{base_pos}"),
            kind: "position".into(),
        },
    ])
}

/// A Binance Spot `/api/v3/account`: total (`free + locked`) of `base` then
/// `quote`, both `"deposited"`.
fn binance_spot_balances(response: &Value, base: &str, quote: &str) -> Result<Vec<WalletBalance>> {
    let base_total = crate::binance::parse_spot_asset_total(response, base).map_err(EvmError::new)?;
    let quote_total =
        crate::binance::parse_spot_asset_total(response, quote).map_err(EvmError::new)?;
    Ok(vec![
        WalletBalance {
            asset: base.to_owned(),
            amount: base_total.to_string(),
            kind: "deposited".into(),
        },
        WalletBalance {
            asset: quote.to_owned(),
            amount: quote_total.to_string(),
            kind: "deposited".into(),
        },
    ])
}

/// A Binance USD-M Futures `/fapi/v2/account`: `totalWalletBalance` (wallet
/// collateral excluding unrealized PnL, matching Hyperliquid and Lighter) as
/// `"deposited collateral"`, and `symbol`'s `positionAmt` (`positionSide=BOTH`)
/// as `"position"`.
fn binance_perp_balances(
    response: &Value,
    symbol: &str,
    base: &str,
    quote: &str,
) -> Result<Vec<WalletBalance>> {
    let collateral = response["totalWalletBalance"]
        .as_str()
        .filter(|text| text.parse::<f64>().is_ok_and(f64::is_finite))
        .ok_or_else(|| EvmError::new("Binance USD-M totalWalletBalance invalid"))?;
    let position =
        crate::binance::parse_perp_position_amt(response, symbol).map_err(EvmError::new)?;
    Ok(vec![
        WalletBalance {
            asset: quote.to_owned(),
            amount: collateral.to_owned(),
            kind: "deposited collateral".into(),
        },
        WalletBalance {
            asset: base.to_owned(),
            amount: position.to_owned(),
            kind: "position".into(),
        },
    ])
}

/// A Hyperliquid `clearinghouseState`: the collateral deposited, which is the
/// account value less unrealized PnL (so neither equity nor what is
/// withdrawable), and the coin's signed position.
fn hyperliquid_balances(response: &Value, coin: &str) -> Result<Vec<WalletBalance>> {
    let number = |value: &Value| -> Result<f64> {
        value
            .as_str()
            .and_then(|text| text.parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .ok_or_else(|| EvmError::new("Hyperliquid balance invalid"))
    };
    let positions = response["assetPositions"]
        .as_array()
        .ok_or_else(|| EvmError::new("Hyperliquid positions missing"))?;
    let mut collateral = number(&response["marginSummary"]["accountValue"])?;
    let mut size = BigInt::from(0);
    for entry in positions {
        let position = &entry["position"];
        collateral -= number(&position["unrealizedPnl"])?;
        if position["coin"] == coin {
            let szi = position["szi"]
                .as_str()
                .ok_or_else(|| EvmError::new("Hyperliquid position invalid"))?;
            size += decimal_units(szi)?;
        }
    }
    let amount = decimal_amount(size.magnitude().clone(), 36)?;
    Ok(vec![
        WalletBalance {
            asset: "USDC".into(),
            amount: format!("{collateral:.6}"),
            kind: "deposited collateral".into(),
        },
        WalletBalance {
            asset: coin.into(),
            amount: if size.sign() == Sign::Minus {
                format!("-{amount}")
            } else {
                amount
            },
            kind: "position".into(),
        },
    ])
}

fn bybit_signed_get_blocking(
    client: &reqwest::blocking::Client,
    rest_url: &str,
    path: &str,
    query: &str,
    signer: &crate::bybit::signing::BybitSigner,
) -> Result<Value> {
    let url = format!("{}{path}?{query}", rest_url.trim_end_matches('/'));
    let mut req = client.get(&url);
    for (name, val) in signer.rest_headers(crate::bybit::signing::now_unix_ms(), query) {
        req = req.header(name, val);
    }
    let value: Value = req
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .and_then(reqwest::blocking::Response::json)
        .map_err(|e| EvmError::new(format!("Bybit balance request: {}", e.without_url())))?;
    crate::bybit::check_ret_code(&value, &format!("Bybit {path}")).map_err(EvmError::new)?;
    Ok(value)
}

fn read_bybit_balances(
    rest_url: &str,
    category: crate::bybit::Category,
    symbol: &str,
    base: &str,
    quote: &str,
    api_key: &str,
    api_secret: &str,
) -> Result<Vec<WalletBalance>> {
    let signer = crate::bybit::signing::BybitSigner::new(api_key, api_secret)
        .map_err(EvmError::new)?;
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| EvmError::new(format!("Bybit balance client: {e}")))?;
    match category {
        crate::bybit::Category::Spot => {
            let query = format!("accountType=UNIFIED&coin={base},{quote}");
            let wallet = bybit_signed_get_blocking(
                &client,
                rest_url,
                "/v5/account/wallet-balance",
                &query,
                &signer,
            )?;
            bybit_spot_balances(&wallet, base, quote)
        }
        crate::bybit::Category::Linear => {
            let wallet_query = format!("accountType=UNIFIED&coin={quote}");
            let wallet = bybit_signed_get_blocking(
                &client,
                rest_url,
                "/v5/account/wallet-balance",
                &wallet_query,
                &signer,
            )?;
            let pos_query = format!("category=linear&symbol={symbol}");
            let positions = bybit_signed_get_blocking(
                &client,
                rest_url,
                "/v5/position/list",
                &pos_query,
                &signer,
            )?;
            bybit_linear_balances(&wallet, &positions, symbol, base, quote)
        }
    }
}

fn bybit_spot_balances(wallet_response: &Value, base: &str, quote: &str) -> Result<Vec<WalletBalance>> {
    Ok(vec![
        WalletBalance {
            asset: base.into(),
            amount: crate::bybit::orders::coin_wallet_balance_str(wallet_response, base)
                .map_err(EvmError::new)?,
            kind: "deposited".into(),
        },
        WalletBalance {
            asset: quote.into(),
            amount: crate::bybit::orders::coin_wallet_balance_str(wallet_response, quote)
                .map_err(EvmError::new)?,
            kind: "deposited".into(),
        },
    ])
}

fn bybit_linear_balances(
    wallet_response: &Value,
    positions_response: &Value,
    symbol: &str,
    base: &str,
    quote: &str,
) -> Result<Vec<WalletBalance>> {
    let collateral = crate::bybit::orders::coin_wallet_balance_str(wallet_response, quote)
        .map_err(EvmError::new)?;
    let mut size = BigInt::from(0);
    for (side, raw, _) in crate::bybit::orders::linear_position_rows(positions_response, symbol)
        .map_err(EvmError::new)?
    {
        let magnitude = decimal_units(raw.trim_start_matches('-'))?;
        match side {
            "Buy" => size += magnitude,
            "Sell" => size -= magnitude,
            "" | "None" => {}
            other => {
                return Err(EvmError::new(format!("Bybit position has unknown side {other}")));
            }
        }
    }
    let amount = decimal_amount(size.magnitude().clone(), 36)?;
    Ok(vec![
        WalletBalance {
            asset: quote.into(),
            amount: collateral,
            kind: "deposited collateral".into(),
        },
        WalletBalance {
            asset: base.into(),
            amount: if size.sign() == Sign::Minus && amount != "0" {
                format!("-{amount}")
            } else {
                amount
            },
            kind: "position".into(),
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evm::hex::hex_data;
    use serde_json::json;

    #[test]
    fn token_amounts_keep_precision_and_reject_invalid_decimals() {
        assert_eq!(
            decimal_amount(BigUint::from(1u8), 18).unwrap(),
            "0.000000000000000001"
        );
        assert_eq!(
            decimal_amount(BigUint::from(12345678901234567890u128), 6).unwrap(),
            "12345678901234.56789"
        );
        assert_eq!(decimal_amount(BigUint::from(0u8), 18).unwrap(), "0");
        assert!(decimal_amount(BigUint::from(1u8), 255).is_err());
        assert!(small_uint(&[255; 32]).is_err());
        assert!(word(&[0; 31], 0).is_err());
    }

    #[test]
    fn perpl_bitmap_accounts_for_bank_boundaries_and_reserved_bits() {
        let mut account = vec![0; 9 * 32];
        account[5 * 32 + 31] = 2; // perp 1
        account[5 * 32] = 0xf0; // perp 252; upper three bits are not IDs
        account[6 * 32 + 31] = 1; // perp 253
        account[7 * 32 + 31] = 1; // perp 509
        account[8 * 32 + 31] = 1; // perp 765
        assert_eq!(position_ids(&account).unwrap(), vec![1, 252, 253, 509, 765]);
    }

    #[test]
    fn hello_uses_deposited_collateral_not_equity_or_withdrawable() {
        let data = json!({
            "marginSummary": {"totalRawUsd":"10600.00","accountValue":"10650.00"},
            "withdrawable":"9900.00",
            "assetPositions":[
                {"instrument":"BTC","szi":"-0.1"},
                {"instrument":"BTC","szi":"0.025"},
                {"instrument":"ETH","szi":"25"}
            ]
        });
        let balances = hello_balances(&data, "BTC").unwrap();
        assert_eq!(balances[0].amount, "10600.00");
        assert_eq!(balances[1].amount, "-0.075");
        assert_eq!(hello_balances(&data, "MON").unwrap()[1].amount, "0");
        assert!(hello_balances(&json!({}), "MON").is_err());
        assert!(
            hello_balances(
                &json!({"marginSummary":{"totalRawUsd":"NaN"},"assetPositions":[]}),
                "MON"
            )
            .is_err()
        );
    }

    #[test]
    fn hyperliquid_collateral_is_account_value_less_unrealized_pnl() {
        let data = json!({
            "marginSummary": {"accountValue": "2032.120239", "totalRawUsd": "-9654.572261"},
            "withdrawable": "1451.875",
            "assetPositions": [
                {"type": "oneWay", "position": {"coin": "BTC", "szi": "-0.19397",
                                                "unrealizedPnl": "0.03612"}},
                {"type": "oneWay", "position": {"coin": "ETH", "szi": "2.5",
                                                "unrealizedPnl": "-12.0"}}
            ]
        });
        let balances = hyperliquid_balances(&data, "BTC").unwrap();
        assert_eq!(balances[0].amount, "2044.084119");
        assert_eq!(balances[0].kind, "deposited collateral");
        assert_eq!(balances[1].amount, "-0.19397");
        assert_eq!(balances[1].kind, "position");
        assert_eq!(hyperliquid_balances(&data, "MON").unwrap()[1].amount, "0");
        assert!(hyperliquid_balances(&json!({}), "BTC").is_err());
    }

    #[test]
    fn lighter_reads_collateral_and_the_signed_position() {
        let data = json!({"code": 200, "total": 1, "accounts": [{
            "index": 12345, "collateral": "100.250000",
            "positions": [
                {"market_id": 1, "symbol": "BTC", "sign": 1, "position": "0.5"},
                {"market_id": 91, "symbol": "MON", "sign": -1, "position": "1234.5"}
            ]
        }]});
        let balances = lighter_balances(&data, 91, "LIGHTER.MONUSDCP").unwrap();
        assert_eq!(balances[0].amount, "100.250000");
        assert_eq!(balances[0].kind, "deposited collateral");
        assert_eq!(balances[1].asset, "MON");
        assert_eq!(balances[1].amount, "-1234.5");
        assert_eq!(balances[1].kind, "position");
        let flat = lighter_balances(&data, 2, "LIGHTER.SOLUSDCP").unwrap();
        assert_eq!(flat[1].amount, "0");
        assert!(lighter_balances(&json!({"accounts": []}), 91, "LIGHTER.MONUSDCP").is_err());
        // The owner is an account index, not an address.
        let source = |rest_url: &str| BalanceSource::Lighter {
            rest_url: rest_url.into(),
            market_index: 91,
            instrument: "LIGHTER.MONUSDCP".into(),
        };
        assert!(BalanceReader::new(source("http://x"), "12345".into(), None).is_ok());
        assert!(BalanceReader::new(source("http://x"), "0xabc".into(), None).is_err());
    }

    #[test]
    fn crystal_deposits_include_locked_tokens_without_reading_wallet_balances() {
        let owner = "0x1111111111111111111111111111111111111111";
        let router = "0x2222222222222222222222222222222222222222";
        let market = "0x3333333333333333333333333333333333333333";
        let base = "0x4444444444444444444444444444444444444444";
        let quote = "0x5555555555555555555555555555555555555555";
        let reply =
            |words: Vec<Word>| json!({"jsonrpc":"2.0","id":1,"result":hex_data(words.concat())});
        let symbol = |name: &[u8]| {
            let mut result = [0; 32];
            result[..name.len()].copy_from_slice(name);
            result
        };
        let (url, server) = crate::mock_rpc::mock_rpc(vec![
            (
                "eth_call",
                reply(vec![
                    address_word(&parse_address(quote).unwrap()),
                    address_word(&parse_address(base).unwrap()),
                ]),
            ),
            (
                "eth_call",
                reply(vec![
                    uint_word(3000000),
                    uint_word(1000000),
                    uint_word(2000000),
                ]),
            ),
            ("eth_call", reply(vec![uint_word(6)])),
            ("eth_call", reply(vec![symbol(b"MON")])),
            (
                "eth_call",
                reply(vec![
                    uint_word(7000000),
                    uint_word(5000000),
                    uint_word(2000000),
                ]),
            ),
            ("eth_call", reply(vec![uint_word(6)])),
            ("eth_call", reply(vec![symbol(b"USDC")])),
        ]);
        let reader = BalanceReader::new(
            BalanceSource::Crystal {
                market: market.into(),
                router: router.into(),
                deposited: true,
            },
            owner.into(),
            Some(url),
        )
        .unwrap();
        let balances = reader.read().unwrap();
        assert_eq!(balances[0].amount, "3");
        assert_eq!(balances[1].amount, "7");
        assert!(balances.iter().all(|b| b.kind == "deposited"));
        let calls = server.join().unwrap();
        assert_eq!(calls[1][0]["to"], router);
        assert_eq!(
            calls[1][0]["data"],
            hex_data(encode_call(
                "getDepositedBalance(address,address)",
                &[
                    address_word(&parse_address(owner).unwrap()),
                    address_word(&parse_address(base).unwrap())
                ]
            ))
        );
    }

    #[test]
    fn native_balance_reads_the_accounts_own_mon() {
        let owner = "0x1111111111111111111111111111111111111111";
        let (url, server) = crate::mock_rpc::mock_rpc(vec![(
            "eth_getBalance",
            json!({"jsonrpc":"2.0","id":1,"result":"0x1bc16d674ec80000"}),
        )]);
        let source = BalanceSource::Kuru2 {
            market: owner.into(),
            account_id: None,
        };
        let reader = BalanceReader::new(source.clone(), owner.into(), Some(url)).unwrap();
        assert_eq!(reader.native_balance().unwrap().as_deref(), Some("2"));
        assert_eq!(server.join().unwrap()[0], json!([owner, "latest"]));
        let gasless = BalanceReader::new(source, owner.into(), None).unwrap();
        assert_eq!(gasless.native_balance().unwrap(), None);
    }
    #[test]
    fn okx_reads_spot_and_perp_balances_including_empty_pos() {
        let spot_bal = json!({
            "code": "0",
            "data": [{
                "details": [
                    {"ccy": "BTC", "cashBal": "0.125", "eq": "0.125"},
                    {"ccy": "USDT", "cashBal": "", "eq": "500.5"}
                ]
            }]
        });
        let spot = parse_okx_spot_balances(&spot_bal, "BTC", "USDT");
        assert_eq!(spot.len(), 2);
        assert_eq!((spot[0].asset.as_str(), spot[0].amount.as_str(), spot[0].kind.as_str()), ("BTC", "0.125", "deposited"));
        assert_eq!((spot[1].asset.as_str(), spot[1].amount.as_str(), spot[1].kind.as_str()), ("USDT", "500.5", "deposited"));

        // Perp with signed contracts and an empty `pos: ""` row (closed position).
        let perp_bal = json!({
            "code": "0",
            "data": [{"details": [{"ccy": "USDT", "cashBal": "1000.0", "eq": "1010.0"}]}]
        });
        let perp_pos = json!({
            "code": "0",
            "data": [
                {"instId": "BTC-USDT-SWAP", "pos": ""},
                {"instId": "BTC-USDT-SWAP", "pos": "-2.5"},
                {"instId": "ETH-USDT-SWAP", "pos": "10"}
            ]
        });
        let perp = parse_okx_perp_balances(&perp_bal, &perp_pos, "BTC-USDT-SWAP", "BTC", "USDT", 0.01).unwrap();
        assert_eq!(perp.len(), 2);
        assert_eq!((perp[0].asset.as_str(), perp[0].amount.as_str(), perp[0].kind.as_str()), ("USDT", "1000.0", "deposited collateral"));
        assert_eq!((perp[1].asset.as_str(), perp[1].kind.as_str()), ("BTC", "position"));
        assert!((perp[1].amount.parse::<f64>().unwrap() + 0.025).abs() < 1e-12);
    }

    #[test]
    fn bybit_spot_and_linear_balances_parse_correctly() {
        let wallet = json!({
            "retCode": 0,
            "result": {
                "list": [{
                    "accountType": "UNIFIED",
                    "coin": [
                        { "coin": "BTC", "walletBalance": "0.25", "equity": "0.25" },
                        { "coin": "USDT", "walletBalance": "5000.5", "equity": "5000.5" }
                    ]
                }]
            }
        });
        let spot = bybit_spot_balances(&wallet, "BTC", "USDT").unwrap();
        assert_eq!(spot.len(), 2);
        assert_eq!(spot[0].asset, "BTC");
        assert_eq!(spot[0].amount, "0.25");
        assert_eq!(spot[0].kind, "deposited");
        assert_eq!(spot[1].asset, "USDT");
        assert_eq!(spot[1].amount, "5000.5");
        assert_eq!(spot[1].kind, "deposited");

        let positions = json!({
            "retCode": 0,
            "result": {
                "list": [{
                    "symbol": "BTCUSDT",
                    "side": "Sell",
                    "size": "0.015"
                }]
            }
        });
        let linear = bybit_linear_balances(&wallet, &positions, "BTCUSDT", "BTC", "USDT").unwrap();
        assert_eq!(linear.len(), 2);
        assert_eq!(linear[0].asset, "USDT");
        assert_eq!(linear[0].amount, "5000.5");
        assert_eq!(linear[0].kind, "deposited collateral");
        assert_eq!(linear[1].asset, "BTC");
        assert_eq!(linear[1].amount, "-0.015");
        assert_eq!(linear[1].kind, "position");
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    /// Read-only contract compatibility check. Uses public addresses, no key.
    #[test]
    #[ignore = "requires a Monad RPC"]
    fn read_public_accounts() {
        let rpc =
            std::env::var("WALLET_RPC_URL").unwrap_or_else(|_| "https://rpc.monad.xyz".into());
        let owner = "0x2ac5ab63587d12f547ae04437a18cfe0eb8f8935";
        let sources = [
            BalanceSource::Kuru2 {
                market: "0xc9dE998e272d59a19CEA3783C8dd44f87A86405D".into(),
                account_id: Some(1),
            },
            BalanceSource::Crystal {
                market: "0x39fAE95717cfD4bdA22317F1c124660A166b6BEc".into(),
                router: crate::crystal::DEFAULT_ROUTER.into(),
                deposited: true,
            },
            BalanceSource::Perpl {
                exchange: crate::perpl::DEFAULT_EXCHANGE.into(),
                market_id: 10,
                instrument: "PERPL.MONAUSDP".into(),
            },
        ];
        for (index, source) in sources.into_iter().enumerate() {
            let balances = BalanceReader::new(source, owner.into(), Some(rpc.clone()))
                .unwrap()
                .read()
                .unwrap_or_else(|e| panic!("venue {index}: {e}"));
            assert_eq!(balances.len(), 2);
            assert!(balances.iter().all(|b| !b.asset.is_empty()));
        }
    }
}
