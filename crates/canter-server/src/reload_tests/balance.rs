use super::*;
use axum::http::{HeaderMap, StatusCode};

pub(super) async fn replay(headers: HeaderMap) -> (StatusCode, String) {
    let key = headers["authorization"].to_str().unwrap();
    let mut cny = json!({"currency":"CNY","total_balance":"110.00","granted_balance":"10.00","topped_up_balance":"100.00"});
    let usd = json!({"currency":"USD","total_balance":"-0.01234567890123456789","granted_balance":"0","topped_up_balance":"-0.01234567890123456789"});
    let body = match key {
        "Bearer test-only-first" => json!({"is_available":true,"balance_infos":[cny],"extra":key}),
        "Bearer test-only-next" => json!({"is_available":false,"balance_infos":[cny,usd]}),
        "Bearer test-only-401" => return (StatusCode::UNAUTHORIZED, key.into()),
        "Bearer test-only-403" => return (StatusCode::FORBIDDEN, key.into()),
        "Bearer test-only-429" => return (StatusCode::TOO_MANY_REQUESTS, key.into()),
        "Bearer test-only-503" => return (StatusCode::SERVICE_UNAVAILABLE, key.into()),
        "Bearer test-only-timeout" => return std::future::pending().await,
        "Bearer test-only-empty" => json!({"is_available":true,"balance_infos":[]}),
        "Bearer test-only-amount" => {
            cny["granted_balance"] = json!(key);
            json!({"is_available":true,"balance_infos":[cny]})
        }
        "Bearer test-only-large" => {
            json!({"is_available":true,"balance_infos":[cny],"extra":"x".repeat(65536)})
        }
        _ => return (StatusCode::BAD_REQUEST, key.into()),
    };
    (StatusCode::OK, body.to_string())
}

async fn query(fixture: &Fixture) -> Value {
    let response = fixture
        .client
        .get("http://localhost/v1/balance")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(!body.contains("test-only"));
    let report: canter_protocol::BalanceResponse = serde_json::from_str(&body).unwrap();
    assert!(!format!("{report:?}").contains("test-only"));
    assert!(
        !fs::read_to_string(fixture.root.path().join("server.log"))
            .unwrap()
            .contains("test-only")
    );
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
async fn balance_uses_the_first_official_key_and_follows_hot_reload() {
    let mut fixture = Fixture::new(json!({"providers":{
        "billing":{"base_url":"https://api.deepseek.com/","api_key":"test-only-first",
            "models":{"model":{"context_window":200000}}},
        "other":{"base_url":"https://api.deepseek.com","api_key":"test-only-other",
            "models":{"model":{"context_window":200000}}}
    }}))
    .await;
    let before = chrono::Utc::now().timestamp_millis();
    let first = query(&fixture).await;
    let fetched = first["fetchedAt"].as_i64().unwrap();
    assert!((before..=chrono::Utc::now().timestamp_millis()).contains(&fetched));
    let cny = json!({"currency":"CNY","total":"110.00","granted":"10.00","toppedUp":"100.00"});
    assert_eq!(
        first,
        json!({"status":"ok","provider":"deepseek","available":true,
        "balances":[cny],"fetchedAt":fetched})
    );
    fixture.config["providers"]["billing"]["api_key"] = json!("test-only-next");
    fixture.applied("rotated").await;
    let next = query(&fixture).await;
    assert_eq!(next["available"], false);
    assert_eq!(
        next["balances"],
        json!([cny,{"currency":"USD","total":"-0.01234567890123456789",
        "granted":"0","toppedUp":"-0.01234567890123456789"}])
    );
    fixture.shutdown().await;
}

#[tokio::test]
async fn balance_errors_never_include_amounts_or_upstream_details() {
    let mut fixture = Fixture::new(json!({"base_url":"https://api.deepseek.com"})).await;
    for (case, code) in [
        ("401", "authenticationFailed"),
        ("403", "authenticationFailed"),
        ("429", "rateLimited"),
        ("503", "upstreamError"),
        ("empty", "invalidResponse"),
        ("amount", "invalidResponse"),
        ("large", "invalidResponse"),
        ("timeout", "timeout"),
        ("offline", "network"),
    ] {
        if case == "offline" {
            fixture.model.abort();
            let _ = (&mut fixture.model).await;
        }
        fixture.config["api_key"] = json!(format!("test-only-{case}"));
        fixture.applied(case).await;
        let error = query(&fixture).await;
        let message = error["message"].as_str().unwrap();
        assert!(!message.is_empty());
        if case == "503" {
            assert!(message.contains("503"));
        }
        assert_eq!(
            error,
            json!({"status":"error","code":code,"message":message}),
            "{case}"
        );
    }
    fixture.shutdown().await;
}
