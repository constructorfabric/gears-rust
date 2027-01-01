//! A TCP proxy in front of a server that can hold back the answer to one
//! `BEGIN`, as `libs/toolkit-db/src/tx_begin_live_tests.rs` has: what is done
//! while the answer is held is done with the `BEGIN` in flight.

use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gate {
    /// Everything passes.
    Open,
    /// The server's answer to the next `BEGIN` a client sends is held.
    Armed,
    /// A `BEGIN` has gone to the server, and its answer is held.
    Holding,
}

pub struct BeginGate {
    /// The url given to [`BeginGate::start`], through the proxy.
    pub url: String,
    gate: Arc<watch::Sender<Gate>>,
}

impl BeginGate {
    /// A proxy to the server of `url` (`mysql://{user}@{address}/{database}`).
    /// It reads what the client sends, so its url turns TLS off.
    pub async fn start(url: &str) -> Self {
        let (user, rest) = url.split_once('@').unwrap();
        let (server, database) = rest.split_once('/').unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = listener.local_addr().unwrap();
        let gate = Arc::new(watch::Sender::new(Gate::Open));
        let (shared, server) = (Arc::clone(&gate), server.to_owned());
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let upstream = TcpStream::connect(&server).await.unwrap();
                let (client_read, client_write) = client.into_split();
                let (server_read, server_write) = upstream.into_split();
                tokio::spawn(client_to_server(
                    client_read,
                    server_write,
                    Arc::clone(&shared),
                ));
                tokio::spawn(server_to_client(
                    server_read,
                    client_write,
                    shared.subscribe(),
                ));
            }
        });
        Self {
            url: format!("{user}@{proxy}/{database}?ssl-mode=disabled"),
            gate,
        }
    }

    /// Drives `call` until the server's answer to its `BEGIN` is held, drops
    /// it there, and lets the answer through.
    pub async fn drop_in_begin<T: std::fmt::Debug>(&self, call: impl Future<Output = T>) {
        self.gate.send_replace(Gate::Armed);
        let mut gate = self.gate.subscribe();
        tokio::select! {
            held = gate.wait_for(|gate| *gate == Gate::Holding) => drop(held.unwrap()),
            ended = call => panic!("the call ended with no BEGIN held: {ended:?}"),
        }
        self.gate.send_replace(Gate::Open);
    }
}

async fn client_to_server(
    mut client: OwnedReadHalf,
    mut server: OwnedWriteHalf,
    gate: Arc<watch::Sender<Gate>>,
) {
    let mut buf = vec![0; 64 * 1024];
    while let Ok(read @ 1..) = client.read(&mut buf).await {
        let bytes = &buf[..read];
        // Closed before the BEGIN reaches the server, so its answer is always
        // held.
        gate.send_if_modified(|gate| {
            let hold = *gate == Gate::Armed && bytes.windows(5).any(|word| word == b"BEGIN");
            if hold {
                *gate = Gate::Holding;
            }
            hold
        });
        if server.write_all(bytes).await.is_err() {
            break;
        }
    }
}

async fn server_to_client(
    mut server: OwnedReadHalf,
    mut client: OwnedWriteHalf,
    mut gate: watch::Receiver<Gate>,
) {
    let mut buf = vec![0; 64 * 1024];
    while let Ok(read @ 1..) = server.read(&mut buf).await {
        if gate.wait_for(|gate| *gate != Gate::Holding).await.is_err()
            || client.write_all(&buf[..read]).await.is_err()
        {
            break;
        }
    }
}
