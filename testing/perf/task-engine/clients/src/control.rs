//! The control port: the suite starts a stage, waits for its end, and reads its numbers.

use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::Instant;

use std::sync::Arc;

use crate::client::{Config, Order, start_creators};
use crate::http::{json_num, read_request, respond};
use crate::stages::{STAGES, Stage, numbers};

type Orders = watch::Sender<Option<Order>>;

fn stage_of(name: &str) -> Option<Stage> {
    STAGES
        .iter()
        .find(|(_, known)| *known == name)
        .map(|(stage, _)| *stage)
}

/// `POST /connect` starts a stage. `delay_ms` lets the stage begin in all containers at the same moment.
/// The stage `deliver` also needs `creators`, and `lead_ms`: how long the clients wait before the first task is created.
/// `GET /connect` has its numbers, and `GET /connect/ended` only the number of clients that ended it.
fn handle(
    config: &Arc<Config>,
    orders: &Orders,
    method: &str,
    path: &str,
    body: &[u8],
) -> (u16, String) {
    let (name, more) = path
        .trim_start_matches('/')
        .split_once('/')
        .unwrap_or((path.trim_start_matches('/'), ""));
    let Some(stage) = stage_of(name) else {
        return (404, "{}".to_owned());
    };
    match (method, more) {
        ("POST", "") => {
            let (Some(delay), Some(timeout)) =
                (json_num(body, "delay_ms"), json_num(body, "timeout_secs"))
            else {
                return (
                    400,
                    "{\"error\":\"`delay_ms` and `timeout_secs` are needed\"}".to_owned(),
                );
            };
            let start = Instant::now() + Duration::from_millis(delay);
            let order = Order {
                stage,
                start,
                deadline: start + Duration::from_secs(timeout),
            };
            if stage == Stage::Deliver {
                let (Some(creators), Some(lead)) =
                    (json_num(body, "creators"), json_num(body, "lead_ms"))
                else {
                    return (
                        400,
                        "{\"error\":\"`creators` and `lead_ms` are needed\"}".to_owned(),
                    );
                };
                start_creators(config, creators, start + Duration::from_millis(lead), order);
            }
            orders.send_replace(Some(order));
            (200, "{}".to_owned())
        }
        ("GET", "") => (200, numbers(stage).json()),
        ("GET", "ended") => (200, format!("{{\"ended\":{}}}", numbers(stage).ended)),
        _ => (404, "{}".to_owned()),
    }
}

async fn connection(config: Arc<Config>, orders: Orders, mut stream: TcpStream) {
    let mut buf = Vec::new();
    while let Ok(Some(request)) = read_request(&mut stream, &mut buf).await {
        let (status, body) = handle(&config, &orders, request.method, request.path, request.body);
        if respond(&mut stream, status, &body).await.is_err() {
            break;
        }
    }
}

pub async fn serve(address: &str, config: Arc<Config>, orders: Orders) -> std::io::Result<()> {
    let listener = TcpListener::bind(address).await?;
    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(connection(config.clone(), orders.clone(), stream));
    }
}
