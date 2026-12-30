//! `te-clients`: many tenants that are connected to Task Engine at the same time. See `../../README.md`.
//!
//! One process has up to about 60,000 clients, because one IP address has no more ports for one server. So the suite
//! starts several containers. It tells all of them to begin a stage at the same moment, and adds their numbers.

mod client;
mod control;
mod http;
mod stages;

use std::collections::HashMap;
use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use tokio::time::Instant;

const USAGE: &str = "\
te-clients --option value...

  --server HOST:PORT    Task Engine
  --base PATH           The path before `/tasks`
  --health PATH         A path that answers without a token: the first request of a new connection
  --token-prefix TEXT   A token is `<prefix>.<tenant-ids><tenant in hex>.<user-ids><tenant in hex>0000`
  --tenant-ids TEXT
  --user-ids TEXT
  --first-tenant N      Client `i` is a user of tenant `first-tenant + i * step`
  --step N
  --count N             The number of clients
  --queue ID            The queue of the tasks
  --task-type ID        The type of the tasks
  --source TEXT         The first part of the idempotency keys: a new one for each round
  --input-size BYTES    The size of the request that creates a task
  --control ADDR:PORT   The control port [0.0.0.0:9000]
";

struct Args(HashMap<String, String>);

impl Args {
    fn text(&self, name: &str) -> String {
        self.0
            .get(name)
            .cloned()
            .unwrap_or_else(|| fail(&format!("--{name} is missing\n\n{USAGE}")))
    }

    fn number(&self, name: &str) -> u64 {
        let text = self.text(name);
        text.parse()
            .unwrap_or_else(|_| fail(&format!("--{name} is not a number: {text}")))
    }
}

fn fail(message: &str) -> ! {
    eprintln!("ERROR te-clients: {message}");
    std::process::exit(2);
}

#[tokio::main]
async fn main() {
    let mut words = std::env::args().skip(1);
    let mut options = HashMap::from([("control".to_owned(), "0.0.0.0:9000".to_owned())]);
    while let Some(word) = words.next() {
        let Some(name) = word.strip_prefix("--") else {
            fail(&format!("`{word}` is not an option\n\n{USAGE}"))
        };
        let value = words
            .next()
            .unwrap_or_else(|| fail(&format!("--{name} needs a value")));
        options.insert(name.to_owned(), value);
    }
    let args = Args(options);
    let server = args.text("server");
    let config = client::Config {
        server: server
            .to_socket_addrs()
            .ok()
            .and_then(|mut found| found.next())
            .unwrap_or_else(|| fail(&format!("cannot resolve the address `{server}`"))),
        base: args.text("base"),
        health: args.text("health"),
        token_prefix: args.text("token-prefix"),
        tenant_ids: args.text("tenant-ids"),
        user_ids: args.text("user-ids"),
        first_tenant: args.number("first-tenant"),
        step: args.number("step"),
        queue: args.text("queue"),
        task_type: args.text("task-type"),
        source: args.text("source"),
        input_size: args.number("input-size") as usize,
        sent: (0..args.number("count"))
            .map(|_| AtomicU64::new(0))
            .collect(),
        epoch: Instant::now(),
    };
    let config = Arc::new(config);
    let orders = client::start_all(&config);
    if let Err(error) = control::serve(&args.text("control"), config, orders).await {
        fail(&error.to_string());
    }
}
