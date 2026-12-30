//! One client: a user of one tenant, with one connection and one task.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, sleep, sleep_until, timeout_at};

use crate::http::{Conn, Failure, json_num, json_str};
use crate::stages::{End, Stage, numbers};

/// How long a claim waits for a task. Every tenant has its task when the claims start, so none should wait.
const CLAIM_WAIT_SECS: u64 = 20;
/// In the stage `wait`, a client asks for work this many times. Each claim waits for a task that never comes.
const WAITS: u32 = 3;
const WAIT_SECS: u64 = 5;
/// In the stage `deliver`, a claim waits as long as the server allows.
const DELIVER_WAIT_SECS: u64 = 50;
/// Longer than the server lets a request run (40 seconds, and 75 for a claim).
const PATIENCE: Duration = Duration::from_secs(80);

pub struct Config {
    pub server: SocketAddr,
    pub base: String,
    pub health: String,
    pub token_prefix: String,
    pub tenant_ids: String,
    pub user_ids: String,
    pub first_tenant: u64,
    pub step: u64,
    pub queue: String,
    pub task_type: String,
    pub source: String,
    pub input_size: usize,
    /// For each client, when the create request of its task of the stage `deliver` was sent. In microseconds after
    /// `epoch`, 0 before that.
    pub sent: Vec<AtomicU64>,
    pub epoch: Instant,
}

impl Config {
    fn tenant(&self, index: usize) -> u64 {
        self.first_tenant + index as u64 * self.step
    }

    fn token(&self, tenant: u64) -> String {
        format!(
            "{}.{}{tenant:012x}.{}{tenant:08x}0000",
            self.token_prefix, self.tenant_ids, self.user_ids
        )
    }

    fn now(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }
}

/// What all clients must do now.
#[derive(Clone, Copy)]
pub struct Order {
    pub stage: Stage,
    pub start: Instant,
    pub deadline: Instant,
}

/// What one try of a stage gave.
enum Try {
    /// Done, with the time of the request.
    Done(Duration),
    /// The server has no room now, and says when to come back.
    Refused(Duration),
    /// The claim got no task.
    Empty(Duration),
    /// One request of several is done, with its time. The next one comes after the pause.
    More(Duration, Duration),
    Failed(String),
    /// An earlier stage left nothing to work with.
    Impossible,
}

struct Client {
    config: Arc<Config>,
    /// The place of the client in this process.
    index: usize,
    tenant: u64,
    token: String,
    conn: Conn,
    /// The identifier and the lease token of the claimed task.
    task: Option<(String, String)>,
    /// The session of the worker, from the claim. A heartbeat needs it.
    session: String,
    /// Claims of the stage `wait` that are done.
    waits: u32,
    /// The task of the stage `deliver` is started.
    started: bool,
    created: bool,
    /// Counts the pauses, see `spread`.
    pauses: u64,
}

/// Starts the clients. They wait for the orders that go into the returned sender.
pub fn start_all(config: &Arc<Config>) -> watch::Sender<Option<Order>> {
    let (sender, receiver) = watch::channel(None);
    for index in 0..config.sent.len() {
        let client = Client::new(config, index);
        tokio::spawn(client.live(receiver.clone()));
    }
    sender
}

/// Creates one task for each client of this process, with a few connections of their own: the clients use theirs to wait.
pub fn start_creators(config: &Arc<Config>, creators: u64, first: Instant, order: Order) {
    let next = Arc::new(AtomicUsize::new(0));
    for number in 0..creators {
        let (config, next) = (config.clone(), next.clone());
        tokio::spawn(async move {
            sleep_until(first).await;
            if number == 0 {
                numbers(Stage::Deliver).begin_now();
            }
            let mut creator = Client::new(&config, 0);
            // A creator that is late has nothing to report: its client does not get a task, and is late too
            let _ = timeout_at(order.deadline, async {
                loop {
                    let index = next.fetch_add(1, Relaxed);
                    if index >= config.sent.len() {
                        break;
                    }
                    creator.create_for(index).await;
                }
            })
            .await;
            creator.conn.close();
        });
    }
}

impl Client {
    fn new(config: &Arc<Config>, index: usize) -> Self {
        let tenant = config.tenant(index);
        Self {
            config: config.clone(),
            index,
            tenant,
            token: config.token(tenant),
            conn: Conn::new(config.server),
            task: None,
            session: String::new(),
            waits: 0,
            started: false,
            created: false,
            pauses: 0,
        }
    }

    async fn live(mut self, mut orders: watch::Receiver<Option<Order>>) {
        while orders.changed().await.is_ok() {
            let Some(order) = *orders.borrow_and_update() else {
                continue;
            };
            sleep_until(order.start).await;
            numbers(order.stage).begin();
            let end = match timeout_at(order.deadline, self.stage(order.stage)).await {
                Ok(end) => end,
                Err(_) => {
                    // A request can be on its way, so the connection is of no use any more
                    self.conn.close();
                    End::Late
                }
            };
            numbers(order.stage).end(end);
        }
    }

    /// Tries until the work of the stage is done.
    async fn stage(&mut self, stage: Stage) -> End {
        let begin = Instant::now();
        loop {
            match self.attempt(stage).await {
                Try::Done(request) => {
                    return End::Done {
                        whole: begin.elapsed(),
                        request,
                    };
                }
                Try::Impossible => return End::Skipped,
                Try::Refused(wait) => {
                    numbers(stage).refused += 1;
                    sleep(self.spread(wait)).await;
                }
                Try::Empty(wait) => {
                    numbers(stage).empty += 1;
                    sleep(self.spread(wait)).await;
                }
                Try::More(request, pause) => {
                    numbers(stage).request(request);
                    if !pause.is_zero() {
                        sleep(self.spread(pause)).await;
                    }
                }
                Try::Failed(kind) => {
                    let status = kind.starts_with("http");
                    if numbers(stage).error(&kind) {
                        let body = if status { self.conn.body() } else { b"" };
                        let body = String::from_utf8_lossy(&body[..body.len().min(500)]);
                        eprintln!("ERROR tenant {}: {kind} {body}", self.tenant);
                    }
                    sleep(self.spread(Duration::from_secs(1))).await;
                }
            }
        }
    }

    /// One to two times `wait`. Clients that were refused together must not come back together.
    fn spread(&mut self, wait: Duration) -> Duration {
        self.pauses += 1;
        let mut x = self.tenant.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ self.pauses.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 30)).wrapping_mul(0x94d0_49bb_1331_11eb);
        wait.mul_f64(1.0 + ((x ^ (x >> 31)) % 1000) as f64 / 1000.0)
    }

    async fn attempt(&mut self, stage: Stage) -> Try {
        let base = &self.config.base;
        let task = self.task.clone();
        match stage {
            Stage::Connect => self.connect().await,
            Stage::Disconnect => {
                self.conn.close();
                Try::Done(Duration::ZERO)
            }
            Stage::Wait => self.wait().await,
            Stage::Deliver => self.receive().await,
            Stage::Finish => self.finish().await,
            Stage::Create => {
                let result = self.create("").await;
                self.created |= matches!(result, Try::Done(_));
                result
            }
            Stage::Claim => {
                if !self.created {
                    return Try::Impossible;
                }
                let body = self.claim_body(CLAIM_WAIT_SECS);
                let path = format!("{base}/tasks/claim");
                let result = self.post(&path, "", &body, &[200]).await;
                if matches!(result, Try::Done(_)) && !self.take_claim() {
                    let wait = json_num(self.conn.body(), "retry_after_ms").unwrap_or(0);
                    return Try::Empty(Duration::from_millis(wait.max(100)));
                }
                result
            }
            Stage::Heartbeat => {
                let Some((id, lease)) = task else {
                    return Try::Impossible;
                };
                let body = format!(
                    "{{\"session_id\":\"{}\",\"leases\":[{{\"task_id\":\"{id}\",\"lease_token\":\"{lease}\"}}]}}",
                    self.session
                );
                let path = format!("{base}/tasks/heartbeat");
                let result = self.post(&path, "", &body, &[200]).await;
                if matches!(result, Try::Done(_))
                    && json_str(self.conn.body(), "status") != Some("active")
                {
                    return Try::Failed("lease_not_active".to_owned());
                }
                result
            }
            Stage::Start | Stage::Progress | Stage::Complete => {
                let Some((id, lease)) = task else {
                    return Try::Impossible;
                };
                let (name, more, good) = match stage {
                    Stage::Start => ("start", "", 200),
                    Stage::Progress => ("progress", ",\"progress\":{\"percent\":50}", 204),
                    _ => ("complete", ",\"result\":{\"code\":\"success\"}", 200),
                };
                let path = format!("{base}/tasks/{id}/{name}");
                self.post(
                    &path,
                    "",
                    &format!("{{\"lease_token\":\"{lease}\"{more}}}"),
                    &[good],
                )
                .await
            }
        }
    }

    fn claim_body(&self, wait_secs: u64) -> String {
        format!(
            "{{\"queues\":[\"{}\"],\"max_tasks\":1,\"wait_secs\":{wait_secs},\"worker_id\":\"tenant-{}\"}}",
            self.config.queue, self.tenant
        )
    }

    /// Creates a task of the tenant. `stage` is a part of the key, so that a tenant can have a task for each stage.
    async fn create(&mut self, stage: &str) -> Try {
        let head = format!(
            "{{\"type\":\"{}\",\"input\":{{\"number\":{},\"details\":\"",
            self.config.task_type, self.tenant
        );
        let pad = self.config.input_size.saturating_sub(head.len() + 3);
        let body = format!("{head}{:x<pad$}\"}}}}", "");
        // The same key in every try: a create that lost its answer makes no second task
        let key = format!(
            "idempotency-key: {}{stage}-{}\r\n",
            self.config.source, self.tenant
        );
        let path = format!("{}/tasks", self.config.base);
        self.post(&path, &key, &body, &[200, 201]).await
    }

    /// Creates the task for client `index`, and tries until it is created.
    async fn create_for(&mut self, index: usize) {
        let config = self.config.clone();
        self.tenant = config.tenant(index);
        self.token = config.token(self.tenant);
        config.sent[index].store(config.now(), Relaxed);
        loop {
            match self.create("-d").await {
                Try::Refused(wait) => {
                    numbers(Stage::Deliver).refused += 1;
                    sleep(self.spread(wait)).await;
                    // There was no task before this try
                    config.sent[index].store(config.now(), Relaxed);
                }
                Try::Failed(kind) => {
                    // The task can exist already, so its time goes on
                    if numbers(Stage::Deliver).error(&format!("create_{kind}")) {
                        eprintln!("ERROR tenant {}: create: {kind}", self.tenant);
                    }
                    sleep(self.spread(Duration::from_secs(1))).await;
                }
                _ => return,
            }
        }
    }

    /// Waits for the task that a creator makes. The time of the result begins with the request that creates it.
    async fn receive(&mut self) -> Try {
        let path = format!("{}/tasks/claim", self.config.base);
        let body = self.claim_body(DELIVER_WAIT_SECS);
        match self.post(&path, "", &body, &[200]).await {
            Try::Done(_) => {}
            other => return other,
        }
        let now = self.config.now();
        if !self.take_claim() {
            // Without a pause, the server held the claim, and the client asks again at once
            let pause = json_num(self.conn.body(), "retry_after_ms");
            if pause.is_none() {
                numbers(Stage::Deliver).held += 1;
            }
            return Try::Empty(Duration::from_millis(pause.unwrap_or_default()));
        }
        match self.config.sent[self.index].load(Relaxed) {
            0 => Try::Failed("unexpected_task".to_owned()),
            sent => Try::Done(Duration::from_micros(now.saturating_sub(sent))),
        }
    }

    /// Ends the task of the stage `deliver`, so that the next stages begin without a task.
    async fn finish(&mut self) -> Try {
        let Some((id, lease)) = self.task.clone() else {
            return Try::Impossible;
        };
        let base = self.config.base.clone();
        if !self.started {
            let body = format!("{{\"lease_token\":\"{lease}\"}}");
            let path = format!("{base}/tasks/{id}/start");
            match self.post(&path, "", &body, &[200]).await {
                Try::Done(_) => self.started = true,
                other => return other,
            }
        }
        let body = format!("{{\"lease_token\":\"{lease}\",\"result\":{{\"code\":\"success\"}}}}");
        let path = format!("{base}/tasks/{id}/complete");
        let result = self.post(&path, "", &body, &[200]).await;
        if matches!(result, Try::Done(_)) {
            self.task = None;
        }
        result
    }

    /// Keeps the task of the last answer. Returns false if the answer has none.
    fn take_claim(&mut self) -> bool {
        let answer = self.conn.body();
        // `task` is the first object of a claim, and it is the only one with an `id`
        let (Some(id), Some(lease)) = (json_str(answer, "id"), json_str(answer, "lease_token"))
        else {
            return false;
        };
        let session = json_str(answer, "session_id").unwrap_or_default();
        let found = (id.to_owned(), lease.to_owned(), session.to_owned());
        self.task = Some((found.0, found.1));
        self.session = found.2;
        true
    }

    /// Asks for work when there is none, as a worker does most of its life. The time of the result is only what the server
    /// added: a claim that it held for `WAIT_SECS` was meant to take so long.
    async fn wait(&mut self) -> Try {
        let path = format!("{}/tasks/claim", self.config.base);
        let took = match self
            .post(&path, "", &self.claim_body(WAIT_SECS), &[200])
            .await
        {
            Try::Done(took) => took,
            other => return other,
        };
        let answer = self.conn.body();
        if json_str(answer, "lease_token").is_some() {
            return Try::Failed("unexpected_task".to_owned());
        }
        // Only a claim that the server did not hold has it
        let pause = json_num(answer, "retry_after_ms").map(Duration::from_millis);
        let added = match pause {
            Some(_) => took,
            None => {
                numbers(Stage::Wait).held += 1;
                took.saturating_sub(Duration::from_secs(WAIT_SECS))
            }
        };
        self.waits += 1;
        if self.waits < WAITS {
            return Try::More(added, pause.unwrap_or_default());
        }
        self.waits = 0;
        Try::Done(added)
    }

    /// Opens the connection, and sends one small request. The kernel of the server accepts a connection before the server
    /// does, and also when the server never will. So only an answer says that the client is connected.
    async fn connect(&mut self) -> Try {
        let begin = Instant::now();
        if let Err(error) = self.conn.connect().await {
            return Try::Failed(error.name().to_owned());
        }
        let took = begin.elapsed();
        let health = self.config.health.clone();
        match self.conn.call("GET", &health, "", "", "", PATIENCE).await {
            Ok(200) => Try::Done(took),
            Ok(status) => {
                self.conn.close();
                Try::Failed(format!("http_{status}"))
            }
            Err(error) => Try::Failed(error.name().to_owned()),
        }
    }

    async fn post(&mut self, path: &str, headers: &str, body: &str, good: &[u16]) -> Try {
        // The connection of the first stage was lost. The reason is counted already, or the server has closed it
        if !self.conn.is_open()
            && let Try::Failed(kind) = self.connect().await
        {
            return Try::Failed(kind);
        }
        let begin = Instant::now();
        match self
            .conn
            .call("POST", path, &self.token, headers, body, PATIENCE)
            .await
        {
            Ok(status) if good.contains(&status) => Try::Done(begin.elapsed()),
            Ok(429) => Try::Refused(self.conn.retry_after.unwrap_or(Duration::from_secs(1))),
            Ok(503) if self.conn.retry_after.is_some() => {
                Try::Refused(self.conn.retry_after.unwrap_or_default())
            }
            Ok(status) => Try::Failed(format!("http_{status}")),
            Err(Failure::Timeout) => Try::Failed("timeout".to_owned()),
            Err(error) => Try::Failed(error.name().to_owned()),
        }
    }
}
