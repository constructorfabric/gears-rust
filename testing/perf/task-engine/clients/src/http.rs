//! HTTP/1.1 by hand, for the clients and for the control port.
//!
//! A simulated client must cost a few kilobytes. An HTTP library keeps its own buffers and tasks for a
//! connection, so one connection here is a socket and one small buffer. Requests are never pipelined: one side
//! sends a whole message and waits for the whole answer.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

use crate::stages::CONNECTED;

const SOCKET_BUFFER: u32 = 4096;

/// Why a request got no answer.
#[derive(Clone, Copy, Debug)]
pub enum Failure {
    Connect,
    Io,
    Timeout,
}

impl Failure {
    pub fn name(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Io => "lost_connection",
            Self::Timeout => "timeout",
        }
    }
}

/// The parts of a message head that this program reads.
#[derive(Default)]
pub struct Head {
    /// The first line, without the line break.
    pub first: (usize, usize),
    pub content_length: Option<usize>,
    pub chunked: bool,
    pub close: bool,
    pub retry_after_secs: Option<u64>,
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len())
        .position(|window| window == needle)
}

fn parse_head(buf: &[u8], end: usize) -> Head {
    let mut head = Head::default();
    let mut start = 0;
    let mut first = true;
    while start < end {
        let stop = find(&buf[start..end], b"\r\n").map_or(end, |at| start + at);
        if first {
            head.first = (start, stop);
            first = false;
        } else if let Some(colon) = buf[start..stop].iter().position(|byte| *byte == b':') {
            let name = &buf[start..start + colon];
            let mut from = start + colon + 1;
            while from < stop && buf[from] == b' ' {
                from += 1;
            }
            let value = &buf[from..stop];
            if name.eq_ignore_ascii_case(b"content-length") {
                head.content_length = std::str::from_utf8(value)
                    .ok()
                    .and_then(|text| text.trim().parse().ok());
            } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
                head.chunked = value.eq_ignore_ascii_case(b"chunked");
            } else if name.eq_ignore_ascii_case(b"connection") {
                head.close = value.eq_ignore_ascii_case(b"close");
            } else if name.eq_ignore_ascii_case(b"retry-after") {
                head.retry_after_secs = std::str::from_utf8(value)
                    .ok()
                    .and_then(|text| text.trim().parse().ok());
            }
        }
        start = stop + 2;
    }
    head
}

async fn fill(stream: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<()> {
    if buf.capacity() - buf.len() < 256 {
        buf.reserve(512);
    }
    if stream.read_buf(buf).await? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// Reads one message into `buf`. Returns its head and where its body is.
///
/// `no_body` is for answers that never have one. `Ok(None)` means that the other side closed the connection
/// before a new message started.
async fn read_message(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    bodiless: impl Fn(&[u8], &Head) -> bool,
) -> io::Result<Option<(Head, usize, usize)>> {
    buf.clear();
    if buf.capacity() > 4096 {
        buf.shrink_to(1024);
    }
    let end = loop {
        if let Some(at) = find(buf, b"\r\n\r\n") {
            break at + 4;
        }
        if buf.len() > 64 * 1024 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        match fill(stream, buf).await {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof && buf.is_empty() => {
                return Ok(None);
            }
            other => other?,
        }
    };
    let head = parse_head(buf, end - 2);
    if bodiless(buf, &head) {
        return Ok(Some((head, end, end)));
    }
    if head.chunked {
        while !buf.ends_with(b"0\r\n\r\n") {
            fill(stream, buf).await?;
        }
        // Take the chunks together, in place
        let mut read = end;
        let mut write = end;
        loop {
            let line = find(&buf[read..], b"\r\n").ok_or(io::ErrorKind::InvalidData)?;
            let size = std::str::from_utf8(&buf[read..read + line])
                .ok()
                .and_then(|text| {
                    usize::from_str_radix(text.split(';').next().unwrap_or("").trim(), 16).ok()
                })
                .ok_or(io::ErrorKind::InvalidData)?;
            read += line + 2;
            if size == 0 {
                break;
            }
            if read + size > buf.len() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            buf.copy_within(read..read + size, write);
            write += size;
            read += size + 2;
        }
        return Ok(Some((head, end, write)));
    }
    let length = head.content_length.unwrap_or(0);
    while buf.len() < end + length {
        fill(stream, buf).await?;
    }
    Ok(Some((head, end, end + length)))
}

/// One connection of one simulated client.
pub struct Conn {
    addr: SocketAddr,
    stream: Option<TcpStream>,
    buf: Vec<u8>,
    body: (usize, usize),
    /// From the `Retry-After` header of the last answer.
    pub retry_after: Option<Duration>,
}

impl Conn {
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            stream: None,
            buf: Vec::new(),
            body: (0, 0),
            retry_after: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.stream.is_some()
    }

    pub async fn connect(&mut self) -> Result<(), Failure> {
        self.close();
        let socket = if self.addr.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        }
        .map_err(|_| Failure::Connect)?;
        // The kernel keeps these buffers for every socket. Small ones are enough for the small messages here
        let _ = socket.set_recv_buffer_size(SOCKET_BUFFER);
        let _ = socket.set_send_buffer_size(SOCKET_BUFFER);
        let stream =
            match tokio::time::timeout(Duration::from_secs(30), socket.connect(self.addr)).await {
                Ok(Ok(stream)) => stream,
                Ok(Err(_)) => return Err(Failure::Connect),
                Err(_) => return Err(Failure::Timeout),
            };
        let _ = stream.set_nodelay(true);
        self.stream = Some(stream);
        CONNECTED.fetch_add(1, Relaxed);
        Ok(())
    }

    pub fn close(&mut self) {
        if self.stream.take().is_some() {
            CONNECTED.fetch_sub(1, Relaxed);
        }
    }

    /// Sends a request and reads the answer. Returns the status. An error closes the connection.
    pub async fn call(
        &mut self,
        method: &str,
        path: &str,
        token: &str,
        headers: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<u16, Failure> {
        let Some(stream) = self.stream.as_mut() else {
            return Err(Failure::Io);
        };
        let bearer = if token.is_empty() {
            String::new()
        } else {
            format!("authorization: Bearer {token}\r\n")
        };
        let request = format!(
            "{method} {path} HTTP/1.1\r\nhost: task-engine\r\n{bearer}\
             content-type: application/json\r\ncontent-length: {}\r\n{headers}\r\n{body}",
            body.len()
        );
        let buf = &mut self.buf;
        let exchange = async {
            stream.write_all(request.as_bytes()).await?;
            // An answer to a request that is not HEAD has no body only for 1xx, 204, and 304
            read_message(stream, buf, |buf, head| {
                matches!(
                    buf.get(head.first.0 + 9..head.first.0 + 12),
                    Some(b"204" | b"304")
                )
            })
            .await
        };
        let result = match tokio::time::timeout(timeout, exchange).await {
            Err(_) => Err(Failure::Timeout),
            Ok(Err(_) | Ok(None)) => Err(Failure::Io),
            Ok(Ok(Some(message))) => Ok(message),
        };
        match result {
            Err(error) => {
                self.close();
                Err(error)
            }
            Ok((head, from, to)) => {
                self.body = (from, to);
                self.retry_after = head.retry_after_secs.map(Duration::from_secs);
                let status = std::str::from_utf8(&self.buf[head.first.0..head.first.1])
                    .ok()
                    .and_then(|line| line.split(' ').nth(1))
                    .and_then(|code| code.parse().ok())
                    .unwrap_or(0);
                if head.close {
                    self.close();
                }
                Ok(status)
            }
        }
    }

    /// The body of the last answer.
    pub fn body(&self) -> &[u8] {
        &self.buf[self.body.0..self.body.1]
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.close();
    }
}

/// A request that the control port got.
pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub body: &'a [u8],
}

/// Reads the next request of a connection. `None` when the client closed it.
pub async fn read_request<'a>(
    stream: &mut TcpStream,
    buf: &'a mut Vec<u8>,
) -> io::Result<Option<Request<'a>>> {
    let Some((head, from, to)) = read_message(stream, buf, |_, _| false).await? else {
        return Ok(None);
    };
    let text = |range: (usize, usize)| std::str::from_utf8(&buf[range.0..range.1]).unwrap_or("");
    let mut first = text(head.first).split(' ');
    let method = first.next().unwrap_or("");
    let path = first.next().unwrap_or("");
    Ok(Some(Request {
        method,
        path,
        body: &buf[from..to],
    }))
}

pub async fn respond(stream: &mut TcpStream, status: u16, body: &str) -> io::Result<()> {
    let length = body.len();
    let answer = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {length}\r\n\r\n{body}"
    );
    stream.write_all(answer.as_bytes()).await
}

/// The value of `"key"` in a JSON text, when it is a string. It does not understand escapes: the values that
/// this program reads are identifiers.
pub fn json_str<'a>(json: &'a [u8], key: &str) -> Option<&'a str> {
    let value = json_value(json, key)?;
    let rest = value.strip_prefix(b"\"")?;
    let end = rest.iter().position(|byte| *byte == b'"')?;
    std::str::from_utf8(&rest[..end]).ok()
}

/// The value of `"key"` in a JSON text, when it is a number without a sign.
pub fn json_num(json: &[u8], key: &str) -> Option<u64> {
    let value = json_value(json, key)?;
    let end = value
        .iter()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(value.len());
    std::str::from_utf8(&value[..end]).ok()?.parse().ok()
}

fn json_value<'a>(json: &'a [u8], key: &str) -> Option<&'a [u8]> {
    let quoted = format!("\"{key}\"");
    let mut from = 0;
    loop {
        let at = from + find(&json[from..], quoted.as_bytes())?;
        let mut rest = &json[at + quoted.len()..];
        while let [b' ' | b'\n' | b'\t', tail @ ..] = rest {
            rest = tail;
        }
        // The same text can also be a value. Then no colon follows it.
        if let [b':', tail @ ..] = rest {
            let mut value = tail;
            while let [b' ' | b'\n' | b'\t', tail @ ..] = value {
                value = tail;
            }
            return Some(value);
        }
        from = at + quoted.len();
    }
}
