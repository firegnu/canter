use super::{App, Arc, Duration, Json, State};
use canter_protocol::{Balance, BalanceErrorCode as Code, BalanceResponse};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde::Deserialize;

const MAX_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
struct Reply {
    is_available: bool,
    balance_infos: Vec<BalanceInfo>,
}

#[derive(Deserialize)]
struct BalanceInfo {
    currency: String,
    total_balance: String,
    granted_balance: String,
    topped_up_balance: String,
}

pub(super) async fn handle(State(app): State<Arc<App>>) -> Json<BalanceResponse> {
    let key = app.reload.as_ref().and_then(|live| live.deepseek_key());
    let Some(key) = key.filter(|key| !key.trim().is_empty()) else {
        return Json(BalanceResponse::Error {
            code: Code::NotConfigured,
            message: "No API key is configured for the official DeepSeek API.".into(),
        });
    };
    Json(
        fetch(&key)
            .await
            .unwrap_or_else(|(code, message)| BalanceResponse::Error { code, message }),
    )
}

type Failure = (Code, String);

fn request_error(error: reqwest::Error) -> Failure {
    if error.is_timeout() {
        (
            Code::Timeout,
            "DeepSeek did not answer within 10 seconds.".into(),
        )
    } else {
        (Code::Network, "Could not reach the DeepSeek API.".into())
    }
}

fn invalid_response() -> Failure {
    (
        Code::InvalidResponse,
        "DeepSeek returned invalid balance data.".into(),
    )
}

async fn fetch(key: &str) -> Result<BalanceResponse, Failure> {
    #[cfg(not(test))]
    let endpoint = "https://api.deepseek.com/user/balance";
    #[cfg(test)]
    let endpoint = {
        let port: u16 = std::env::var("CANTER_RELOAD_TEST_PORT")
            .unwrap()
            .parse()
            .unwrap();
        format!("http://127.0.0.1:{port}/user/balance")
    };
    let authentication_failed = || {
        (
            Code::AuthenticationFailed,
            "DeepSeek API authentication failed.".into(),
        )
    };
    let mut authorization =
        HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| authentication_failed())?;
    authorization.set_sensitive(true);
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(10))
        .user_agent(concat!("canter/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(request_error)?;
    let mut response = client
        .get(endpoint)
        .header(AUTHORIZATION, authorization)
        .send()
        .await
        .map_err(request_error)?;
    match response.status().as_u16() {
        200 => {}
        401 | 403 => return Err(authentication_failed()),
        429 => return Err((Code::RateLimited, "DeepSeek rate limit exceeded.".into())),
        status => {
            return Err((
                Code::UpstreamError,
                format!("DeepSeek returned HTTP {status}."),
            ));
        }
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
    {
        return Err(invalid_response());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(invalid_response());
        }
        body.extend_from_slice(&chunk);
    }
    let reply: Reply = serde_json::from_slice(&body).map_err(|_| invalid_response())?;
    if reply.balance_infos.is_empty() {
        return Err(invalid_response());
    }
    // Only forward validated amounts and currencies, never arbitrary upstream strings.
    static DECIMAL: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\A-?[0-9]+(?:\.[0-9]+)?\z").unwrap());
    let mut balances = Vec::new();
    for info in reply.balance_infos {
        if !matches!(info.currency.as_str(), "CNY" | "USD")
            || [
                &info.total_balance,
                &info.granted_balance,
                &info.topped_up_balance,
            ]
            .iter()
            .any(|amount| !DECIMAL.is_match(amount) || amount.contains(key))
        {
            return Err(invalid_response());
        }
        balances.push(Balance {
            currency: info.currency,
            total: info.total_balance,
            granted: info.granted_balance,
            topped_up: info.topped_up_balance,
        });
    }
    Ok(BalanceResponse::Ok {
        provider: "deepseek".into(),
        available: reply.is_available,
        balances,
        fetched_at: chrono::Utc::now().timestamp_millis(),
    })
}
