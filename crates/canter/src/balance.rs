use crate::Context;
use canter_protocol::BalanceResponse;

type Failure = (&'static str, String);

/// These errors are already written for the user, as in `canter usage`.
fn server_unreachable(error: impl std::fmt::Display) -> Failure {
    ("serverUnreachable", error.to_string())
}

async fn fetch(context: Result<Context, String>) -> Result<BalanceResponse, Failure> {
    let context = context.map_err(server_unreachable)?;
    let connection = if context.server.is_some() {
        context.connect().await.map_err(server_unreachable)?
    } else {
        let local = canter_server::discover(&context.state_dir)
            .await
            .map_err(server_unreachable)?
            .ok_or_else(|| {
                (
                    "serverNotRunning",
                    "The canter server is not running.".into(),
                )
            })?;
        crate::connected(local).map_err(server_unreachable)?
    };
    if let Some(warning) = connection.warning {
        eprintln!("{warning}");
    }
    let client = connection.client;
    client
        .balance()
        .await
        .map_err(|_| server_unreachable("Could not reach the canter server."))?
        .ok_or_else(|| {
            (
                "serverTooOld",
                client.upgrade_hint(
                    "This server is too old for balance; run canter serve --replace and retry",
                ),
            )
        })
}

fn error(json: bool, code: impl serde::Serialize, message: String) -> u8 {
    if json {
        println!(
            "{}",
            serde_json::json!({"status":"error","code":code,"message":message})
        );
    } else {
        eprintln!("{message}");
    }
    1
}

pub async fn run(context: Result<Context, String>, json: bool) -> u8 {
    match fetch(context).await {
        Err((code, message)) => error(json, code, message),
        Ok(BalanceResponse::Error { code, message }) => error(json, code, message),
        Ok(report) if json => {
            println!(
                "{}",
                serde_json::to_string(&report).expect("serialize balance response")
            );
            0
        }
        Ok(BalanceResponse::Ok {
            available,
            balances,
            ..
        }) => {
            for balance in balances {
                println!(
                    "DeepSeek balance: {} {} (granted {}, topped up {})",
                    balance.currency, balance.total, balance.granted, balance.topped_up
                );
            }
            if !available {
                println!("Not enough balance for API calls.");
            }
            0
        }
    }
}
