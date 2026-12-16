use super::budget::{Admission, Gate, Traffic};
use crate::evm::abi::keccak_signature;
use crate::evm::eip712::{Eip712Domain, struct_hash, typed_data_digest};
use crate::evm::hex::{hex_data, parse_address};
use crate::evm::signer::EvmLocalSigner;
use crate::worker::now_timestamp_ns;
use monte_core::ActionLifecycleTimestamps;
use reqwest::{Client, Method, StatusCode, Url};
use serde::Deserialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[path = "rest_shared.rs"]
mod shared;

#[path = "audit.rs"]
mod audit;

static LAST_NONCE: AtomicU64 = AtomicU64::new(0);

pub(super) struct Signer {
    user: String,
    signer: String,
    key: EvmLocalSigner,
    domain: [u8; 32],
    lane: Option<u8>,
}

fn allocate_nonce(now: u64, previous: u64, lane: Option<u8>) -> u64 {
    let minimum = now.max(previous + 1);
    match lane {
        Some(lane) => minimum + u64::from(lane.wrapping_sub(minimum as u8)),
        None => minimum,
    }
}

#[cfg(test)]
#[test]
fn nonce_lanes_are_disjoint_and_monotonic_at_the_same_timestamp() {
    for lane in 0..=255 {
        let mut previous = 0;
        for now in [12345, 12345, 12000, 13000] {
            let next = allocate_nonce(now, previous, Some(lane));
            assert!(next >= now && next > previous);
            assert_eq!(next as u8, lane);
            previous = next;
        }
    }
}

impl Signer {
    pub(super) fn new(user: &str, signer: &str, key: &str, chain_id: u64) -> Result<Self, String> {
        let user = parse_address(user).map_err(|_| "invalid Aster user address")?;
        let signer = parse_address(signer).map_err(|_| "invalid Aster signer address")?;
        let key = EvmLocalSigner::from_private_key_hex(key).map_err(|error| error.to_string())?;
        if signer != key.address() || user == signer {
            return Err(
                "Aster requires a distinct Agent address matching the signer key".to_owned(),
            );
        }
        let domain = Eip712Domain {
            name: "AsterSignTransaction".to_owned(),
            version: "1".to_owned(),
            chain_id,
            verifying_contract: [0; 20],
        }
        .separator();
        Ok(Self {
            user: hex_data(user),
            signer: hex_data(signer),
            key,
            domain,
            lane: super::nonce_lane()?,
        })
    }

    pub(super) fn next_nonce(&self) -> Result<u64, String> {
        let now: u64 = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("Aster nonce clock: {error}"))?
            .as_micros()
            .try_into()
            .map_err(|_| "Aster nonce clock overflow")?;
        let previous = LAST_NONCE
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
                Some(allocate_nonce(now, previous, self.lane))
            })
            .expect("nonce always advances");
        Ok(allocate_nonce(now, previous, self.lane))
    }

    fn sign_query(&self, url: &mut Url, fields: &[(&str, &str)], nonce: u64) -> Result<(), String> {
        let nonce = nonce.to_string();
        url.query_pairs_mut()
            .extend_pairs(fields.iter().copied().chain([
                ("user", self.user.as_str()),
                ("signer", self.signer.as_str()),
                ("nonce", nonce.as_str()),
            ]));
        let query = url.query().expect("signer added query parameters");
        let message = struct_hash("Message(string msg)", &[keccak_signature(query)]);
        let signature = self
            .key
            .sign_digest(&typed_data_digest(&self.domain, &message))
            .map_err(|error| error.to_string())?;
        url.query_pairs_mut()
            .append_pair("signature", &hex_data(signature));
        Ok(())
    }
}

pub(super) struct Rest {
    pub(super) http: Client,
    pub(super) signer: Signer,
    base: Url,
    pub(super) gate: Option<Gate>,
    account_tag: String,
}

impl Rest {
    pub(super) fn new(base: &str, signer: Signer) -> Result<Self, String> {
        let base = Url::parse(base).map_err(|_| "invalid Aster REST URL")?;
        let http = Client::builder()
            .timeout(Duration::from_secs(3))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.to_string())?;
        let gate = (signer.lane.is_some()
            && base.as_str().trim_end_matches('/') == super::REST_URL)
            .then(Gate::host);
        let account_tag = hex_data(&keccak_signature(&signer.user)[..8]);
        Ok(Self {
            account_tag,
            http,
            signer,
            base,
            gate,
        })
    }

    pub(super) async fn request<T: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        params: &[(&str, &str)],
        nonce: u64,
        timing: &mut ActionLifecycleTimestamps,
    ) -> Result<T, RestError> {
        self.scheduled(method, path, params, nonce, timing, (None, None))
            .await
    }

    pub(super) async fn scheduled<T: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        params: &[(&str, &str)],
        nonce: u64,
        timing: &mut ActionLifecycleTimestamps,
        (decision, priority): (Option<u64>, Option<Traffic>),
    ) -> Result<T, RestError> {
        use serde_json::json;
        let mut audit = audit::Audit::new(&method, path, nonce, self.signer.lane);
        audit.0["account_tag"] = json!(self.account_tag);
        audit.0["shared"] = json!(self.gate.is_some());
        let mut probe = false;
        let result = async {
            let traffic = priority.unwrap_or_else(|| match (path, method.as_str()) {
                ("/fapi/v3/order", "DELETE") => Traffic::Urgent,
                ("/fapi/v3/order", "POST") => Traffic::Submit,
                ("/fapi/v3/order", "PUT") => Traffic::Inward,
                ("/fapi/v3/positionSide/dual", _) => Traffic::Essential(30),
                ("/fapi/v3/account" | "/fapi/v3/positionRisk" | "/fapi/v3/userTrades", _) => Traffic::Essential(5),
                _ => Traffic::Essential(1),
            });
            audit.0["traffic"] = json!(format!("{traffic:?}"));
            let mut url = self
                .base
                .join(path)
                .map_err(|_| RestError::Local("invalid Aster endpoint".into()))?;
            self.signer
                .sign_query(&mut url, params, nonce)
                .map_err(RestError::Local)?;
            let request = if method == Method::GET {
                self.http.request(method, url)
            } else {
                let body = url.query().expect("signed query is present").to_owned();
                url.set_query(None);
                self.http
                    .request(method, url)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(body)
            };
            if let Some(gate) = &self.gate {
                match gate
                    .dispatch(traffic, nonce)
                    .map_err(|e| RestError::Local(format!("Aster gate: {e}")))?
                {
                    Admission::Wait(wait, reason) => {
                        audit.0["reason"] = json!(reason);
                        audit.0["wait_ms"] = json!(wait.as_millis());
                        return Err(RestError::Cooldown(wait));
                    }
                    Admission::Probe => {
                        probe = true;
                        audit.0["probe"] = json!(true);
                    }
                    Admission::Send => {}
                }
            }
            timing.send_start_ts = Some(now_timestamp_ns());
            audit.0["send_ns"] = json!(timing.send_start_ts);
            audit.0["decision_to_send_ns"] =
                json!(decision.and_then(|t| timing.send_start_ts?.checked_sub(t)));
            let response = request.send().await.map_err(|error| {
                RestError::Uncertain(format!("Aster {path}: {}", error.without_url()))
            });
            timing.send_done_ts = Some(now_timestamp_ns());
            let response = response?;
            let status = response.status();
            audit.headers(status, response.headers());
            if let Some(gate) = &self.gate && let Err(e) = gate.feedback(response.headers()) {
                eprintln!("Aster quota feedback unavailable: {e}");
            }
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_retry);
            let http_limit = matches!(status.as_u16(), 418 | 429);
            if http_limit
                && let Some(gate) = &self.gate
                && let Err(e) = gate.limited(retry_after, status.as_u16() == 418, nonce)
            {
                eprintln!("Aster shared cooldown failed: {e}");
            }
            // Gateways can return an empty or HTML throttle response.
            let value = match response.json::<serde_json::Value>().await {
                Ok(value) => value,
                Err(_) if matches!(status.as_u16(), 418 | 429) => serde_json::Value::Null,
                Err(_) => {
                    return Err(RestError::Uncertain(format!(
                        "Aster {path} returned invalid JSON (HTTP {status})"
                    )));
                }
            };
            let code = value
                .get("code")
                .and_then(|code| code.as_i64().or_else(|| code.as_str()?.parse().ok()));
            audit.0["code"] = json!(code);
            let limited =
                matches!(status.as_u16(), 418 | 429) || matches!(code, Some(-1003 | -1015));
            if !http_limit
                && limited
                && let Some(gate) = &self.gate
                && let Err(e) = gate.limited(retry_after, false, nonce)
            {
                eprintln!("Aster shared cooldown failed: {e}");
            }
            if status.is_server_error()
                || status.is_redirection()
                || status == StatusCode::REQUEST_TIMEOUT
                || matches!(code, Some(-1006 | -1007))
            {
                return Err(RestError::Uncertain(format!(
                    "Aster {path} HTTP {status}, code {code:?}"
                )));
            }
            if !status.is_success() || code.is_some_and(|code| code < 0) {
                return Err(RestError::Rejected {
                    status,
                    code,
                    message: rejection_message(&value),
                    retry_after,
                });
            }
            serde_json::from_value(value).map_err(|_| {
                RestError::Uncertain(format!("Aster {path} returned an unexpected response"))
            })
        }
        .await;
        if probe
            && result.is_ok()
            && let Some(gate) = &self.gate
            && let Err(e) = gate.success(nonce)
        {
            eprintln!("Aster probe confirmation failed: {e}");
        }
        audit.0["outcome"] = json!(match &result {
            Ok(_) => "ok",
            Err(RestError::Cooldown(_)) => "blocked",
            Err(RestError::Rejected { .. }) => "rejected",
            Err(RestError::Uncertain(_)) => "uncertain",
            Err(RestError::Local(_)) => "local",
        });
        result
    }

    pub(super) async fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<T, String> {
        self.get_checked(path, params)
            .await
            .map_err(|error| format!("Aster {path}: {error}"))
    }

    pub(super) async fn get_checked<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<T, RestError> {
        self.request(
            Method::GET,
            path,
            params,
            self.signer.next_nonce().map_err(RestError::Local)?,
            &mut ActionLifecycleTimestamps::default(),
        )
        .await
    }
}

fn parse_retry(value: &str) -> Option<Duration> {
    if let Ok(n) = value.trim().parse::<u64>() {
        return Some(Duration::from_secs(n));
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    (date.to_utc() - chrono::Utc::now()).to_std().ok()
}

fn rejection_message(value: &serde_json::Value) -> Option<String> {
    let text = value.get("msg")?.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let limit = text.floor_char_boundary(512);
    Some(text[..limit].replace(char::is_control, " "))
}

#[cfg(test)]
#[test]
fn rest_rejection_includes_only_bounded_venue_message() {
    use serde_json::json;
    let response = json!({"code": -5018, "msg": "venue detail\nsecond line", "extra": "internal"});
    let error = RestError::Rejected {
        status: StatusCode::BAD_REQUEST,
        code: Some(-5018),
        message: rejection_message(&response),
        retry_after: None,
    };
    assert_eq!(
        error.to_string(),
        "HTTP 400 Bad Request, code Some(-5018), msg: venue detail second line"
    );
    assert_eq!(
        rejection_message(&json!({"msg": "错".repeat(180)})).unwrap(),
        "错".repeat(170)
    );
    assert_eq!(rejection_message(&json!({"code": -5018})), None);
}

#[derive(Debug, PartialEq)]
pub(super) enum RestError {
    Cooldown(Duration),
    Local(String),
    Uncertain(String),
    Rejected {
        status: StatusCode,
        code: Option<i64>,
        message: Option<String>,
        retry_after: Option<Duration>,
    },
}

impl RestError {
    pub(super) fn throttle(&self) -> Option<Duration> {
        match self {
            Self::Cooldown(delay) => Some(*delay),
            Self::Rejected {
                status,
                code,
                retry_after,
                ..
            } if matches!(status.as_u16(), 418 | 429) || matches!(code, Some(-1003 | -1015)) => {
                Some(retry_after.unwrap_or_default().max(Duration::from_secs(1)))
            }
            _ => None,
        }
    }
}

impl std::fmt::Display for RestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cooldown(delay) => write!(f, "shared cooldown for {delay:?}"),
            Self::Local(error) | Self::Uncertain(error) => f.write_str(error),
            Self::Rejected {
                status,
                code,
                message,
                ..
            } => {
                write!(f, "HTTP {status}, code {code:?}")?;
                if let Some(message) = message {
                    write!(f, ", msg: {message}")?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PositionMode {
    dual_side_position: bool,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Position {
    symbol: String,
    position_side: String,
    position_amt: String,
}

/// Account state required before a perpetual strategy can use the Agent.
#[derive(Debug)]
pub struct AsterAccountCheck {
    pub position: f64,
    pub working_orders: usize,
}

pub async fn check_perp_account(
    user: &str,
    signer: &str,
    key: &str,
    symbol: &str,
) -> Result<AsterAccountCheck, String> {
    let rest = Rest::new(
        super::REST_URL,
        Signer::new(user, signer, key, super::CHAIN_ID)?,
    )?;
    check_account(&rest, symbol).await
}

pub(super) async fn check_account(rest: &Rest, symbol: &str) -> Result<AsterAccountCheck, String> {
    let mode: PositionMode = rest.get("/fapi/v3/positionSide/dual", &[]).await?;
    if mode.dual_side_position {
        return Err("Aster strategy requires one-way position mode".to_owned());
    }
    let position = read_position(rest, symbol).await?;
    let orders: Vec<serde_json::Value> = rest
        .get("/fapi/v3/openOrders", &[("symbol", symbol)])
        .await?;
    Ok(AsterAccountCheck {
        position,
        working_orders: orders.len(),
    })
}

pub(super) async fn read_position(rest: &Rest, symbol: &str) -> Result<f64, String> {
    let positions: Vec<Position> = rest
        .get("/fapi/v3/positionRisk", &[("symbol", symbol)])
        .await?;
    position_value(positions, symbol)
}

pub(super) async fn periodic_position(
    rest: &Rest,
    symbol: &str,
    since: u64,
) -> Result<f64, RestError> {
    if let Some(rows) = shared::periodic::<Vec<Position>>(rest, "positionRisk", since).await?
        && let Some(value) = account_position(rows, symbol).map_err(RestError::Local)?
    {
        return Ok(value);
    }
    let rows = rest
        .get_checked("/fapi/v3/positionRisk", &[("symbol", symbol)])
        .await?;
    position_value(rows, symbol).map_err(RestError::Local)
}

fn account_position(rows: Vec<Position>, symbol: &str) -> Result<Option<f64>, String> {
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|row| row.symbol == symbol)
        .collect();
    if rows.is_empty() {
        return Ok(None);
    }
    position_value(rows, symbol).map(Some)
}

fn position_value(positions: Vec<Position>, symbol: &str) -> Result<f64, String> {
    let mut position = 0.0_f64;
    let mut active = false;
    for row in positions {
        if row.symbol != symbol || row.position_side != "BOTH" || active {
            return Err("unexpected Aster position rows for a one-way market".to_owned());
        }
        position = row
            .position_amt
            .parse()
            .map_err(|_| "invalid Aster position quantity")?;
        if !position.is_finite() {
            return Err("non-finite Aster position".to_owned());
        }
        active = true;
    }
    Ok(position)
}

pub(crate) fn read_balances(
    user: &str,
    signer: &str,
    key: &str,
    symbol: &str,
    telemetry: bool,
) -> Result<Vec<crate::wallet_balances::WalletBalance>, String> {
    use crate::wallet_balances::WalletBalance;
    #[derive(Deserialize, serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Account {
        #[serde(default)]
        positions: Vec<Position>,
        total_wallet_balance: String,
        total_unrealized_profit: String,
        total_margin_balance: String,
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let rest = Rest::new(
        super::REST_URL,
        Signer::new(user, signer, key, super::CHAIN_ID)?,
    )?;
    runtime.block_on(async {
        let snapshot = if telemetry {
            shared::periodic::<Account>(&rest, "account", 0)
                .await
                .map_err(|e| e.to_string())?
        } else {
            None
        };
        let account = match snapshot {
            Some(account) => account,
            None => rest.get("/fapi/v3/account", &[]).await?,
        };
        // Startup always verifies the requested instrument directly.
        let reported = if telemetry {
            account_position(account.positions, symbol)?
        } else {
            None
        };
        let position = match reported {
            Some(position) => position,
            None => read_position(&rest, symbol).await?,
        };
        let base = symbol
            .strip_suffix("USDT")
            .ok_or("Aster symbol must end in USDT")?;
        let usdt = |kind: &str, amount: String| WalletBalance {
            asset: "USDT".into(),
            kind: kind.into(),
            amount,
        };
        Ok(vec![
            usdt("deposited collateral", account.total_wallet_balance),
            WalletBalance {
                asset: base.into(),
                amount: position.to_string(),
                kind: "position".into(),
            },
            usdt("account equity", account.total_margin_balance),
            usdt("unrealized PnL", account.total_unrealized_profit),
        ])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_positions_require_one_valid_one_way_row_for_the_requested_market() {
        let row = |symbol: &str, side: &str, amount: &str| Position {
            symbol: symbol.into(),
            position_side: side.into(),
            position_amt: amount.into(),
        };
        let selected = || row("TESTUSDT", "BOTH", "-2");
        let other = || row("OTHERUSDT", "BOTH", "100");
        assert_eq!(
            account_position(vec![other(), selected()], "TESTUSDT"),
            Ok(Some(-2.0))
        );
        assert_eq!(account_position(vec![other()], "TESTUSDT"), Ok(None));
        assert!(account_position(vec![selected(), selected()], "TESTUSDT").is_err());
        assert!(account_position(vec![row("TESTUSDT", "LONG", "1")], "TESTUSDT").is_err());
        assert!(account_position(vec![row("TESTUSDT", "BOTH", "NaN")], "TESTUSDT").is_err());
    }

    #[test]
    fn aster_signs_exact_encoded_form_and_uses_the_agent_key() {
        let key = "0000000000000000000000000000000000000000000000000000000000000001";
        let agent = "0x7e5f4552091a69125d5dfcb7b8c2659029395bdf";
        let user = "0x0000000000000000000000000000000000000002";
        assert!(Signer::new(agent, agent, key, 1666).is_err());
        let signer = Signer::new(user, agent, key, 1666).unwrap();
        let mut url = Url::parse("https://example.test/fapi/v3/order").unwrap();
        signer
            .sign_query(&mut url, &[("client", "x +y"), ("symbol", "LTCUSDT")], 42)
            .unwrap();
        let (query, signature) = url.query().unwrap().split_once("&signature=").unwrap();
        assert_eq!(
            query,
            format!("client=x+%2By&symbol=LTCUSDT&user={user}&signer={agent}&nonce=42")
        );
        assert!(signature.starts_with("0x"));
        assert_eq!(signature.len(), 132);
        assert!(signer.next_nonce().unwrap() < signer.next_nonce().unwrap());
    }
}
