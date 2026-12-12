//! The broker's event stream read frame by frame, behind [`super`].

use std::time::Duration;

use serde_json::Value;

use super::secrets::redact;

/// Reads SSE frames (`event: <kind>\ndata: <json>\n\n`) off a response,
/// buffering across however the socket splits them; the reports api's feed
/// frames (`id:`, `event:`, `data:`) are read with
/// [`Self::next_feed_frame`]. The bytes are buffered and decoded once per
/// whole frame, so a multi-byte character split across chunks is not
/// mangled. Each frame is redacted ([`redact`]) before its `data` is
/// parsed, so a frame a test compares or prints never holds a planted
/// secret.
#[derive(Debug)]
pub struct SseFrames {
    response: reqwest::Response,
    buffer: Vec<u8>,
}

impl SseFrames {
    /// Sends `request` and keeps the response to read frames from. The
    /// response head arrives within `bound`; frames are bounded as they are
    /// read.
    ///
    /// # Panics
    ///
    /// Panics if the request fails or no response head arrives within `bound`.
    pub async fn open(request: reqwest::RequestBuilder, bound: Duration) -> Self {
        let Ok(sent) = tokio::time::timeout(bound, request.send()).await else {
            panic!("the stream did not open within {bound:?}");
        };
        let response = sent.unwrap_or_else(|error| panic!("open the stream: {error}"));
        Self {
            response,
            buffer: Vec::new(),
        }
    }

    /// The status of the response the stream was opened with.
    pub fn status(&self) -> reqwest::StatusCode {
        self.response.status()
    }

    /// The next frame's kind and data, within `bound`.
    ///
    /// # Panics
    ///
    /// Panics if no whole frame arrives within `bound`, the stream ends or
    /// breaks, or the frame is not `event:` and JSON `data:`.
    pub async fn next(&mut self, bound: Duration) -> (String, Value) {
        let Ok(frame) = tokio::time::timeout(bound, self.read_frame()).await else {
            panic!("no SSE frame within {bound:?}");
        };
        frame
    }

    /// The next frame that is not a `heartbeat`, within `bound` for the whole
    /// wait: an idle stream interleaves heartbeats with the frames a test
    /// waits for, so a bound per frame would never fire.
    ///
    /// # Panics
    ///
    /// Panics as [`Self::next`] does, when `bound` ends before any other frame
    /// arrives.
    pub async fn next_after_heartbeats(&mut self, bound: Duration) -> (String, Value) {
        let wait = async {
            loop {
                let frame = self.read_frame().await;
                if frame.0 != "heartbeat" {
                    return frame;
                }
            }
        };
        let Ok(frame) = tokio::time::timeout(bound, wait).await else {
            panic!("no SSE frame but heartbeats within {bound:?}");
        };
        frame
    }

    /// The next frame of the reports api's feed, within `bound` for the whole
    /// wait: its `id`, its `event` and its JSON `data`. A keep-alive, a block
    /// of `:` comment lines only, is skipped.
    ///
    /// # Panics
    ///
    /// Panics if no frame but keep-alives arrives within `bound`, the stream
    /// ends or breaks, or a frame lacks `id`, `event` or JSON `data`.
    pub async fn next_feed_frame(&mut self, bound: Duration) -> (String, String, Value) {
        let Some(frame) = self.next_feed_frame_or_none(bound).await else {
            panic!("no feed frame but keep-alives within {bound:?}");
        };
        frame
    }

    /// As [`Self::next_feed_frame`], but `None` when no frame but keep-alives
    /// arrives within `bound`, for a test that expects a quiet feed.
    ///
    /// # Panics
    ///
    /// Panics if the stream ends or breaks, or a frame lacks `id`, `event`
    /// or JSON `data`.
    pub async fn next_feed_frame_or_none(
        &mut self,
        bound: Duration,
    ) -> Option<(String, String, Value)> {
        let wait = async {
            loop {
                if let Some(frame) = self.read_feed_block().await {
                    return frame;
                }
            }
        };
        tokio::time::timeout(bound, wait).await.ok()
    }

    /// Reads until one whole block is buffered, without a bound of its own:
    /// `None` for a keep-alive, else the frame's `id`, `event` and `data`.
    async fn read_feed_block(&mut self) -> Option<(String, String, Value)> {
        loop {
            if let Some(end) = self.buffer.windows(2).position(|window| window == b"\n\n") {
                let block: Vec<u8> = self.buffer.drain(..end + 2).collect();
                let block = redact(&String::from_utf8_lossy(&block));
                let lines: Vec<&str> = block.trim_end().lines().collect();
                if lines.iter().all(|line| line.starts_with(':')) {
                    return None;
                }
                let field = |name: &str| {
                    lines
                        .iter()
                        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
                };
                let (Some(id), Some(event), Some(data)) =
                    (field("id"), field("event"), field("data"))
                else {
                    panic!("not a feed frame: {block:?}");
                };
                let Ok(data) = serde_json::from_str(data) else {
                    panic!("feed frame data is not JSON: {block:?}");
                };
                return Some((id.to_owned(), event.to_owned(), data));
            }
            let chunk = self
                .response
                .chunk()
                .await
                .unwrap_or_else(|error| panic!("the feed broke: {error}"));
            let Some(chunk) = chunk else {
                panic!(
                    "the feed ended before a whole frame: {:?}",
                    redact(&String::from_utf8_lossy(&self.buffer))
                );
            };
            self.buffer.extend_from_slice(&chunk);
        }
    }

    /// Reads until one whole frame is buffered, without a bound of its own.
    async fn read_frame(&mut self) -> (String, Value) {
        loop {
            if let Some(end) = self.buffer.windows(2).position(|window| window == b"\n\n") {
                let block: Vec<u8> = self.buffer.drain(..end + 2).collect();
                let block = redact(&String::from_utf8_lossy(&block));
                let Some((kind, data)) = block
                    .trim_end()
                    .strip_prefix("event: ")
                    .and_then(|rest| rest.split_once("\ndata: "))
                else {
                    panic!("not an SSE event block: {block:?}");
                };
                let Ok(data) = serde_json::from_str(data) else {
                    panic!("SSE data is not JSON: {block:?}");
                };
                return (kind.to_owned(), data);
            }
            let chunk = self
                .response
                .chunk()
                .await
                .unwrap_or_else(|error| panic!("the SSE stream broke: {error}"));
            let Some(chunk) = chunk else {
                panic!(
                    "the SSE stream ended before a whole frame: {:?}",
                    redact(&String::from_utf8_lossy(&self.buffer))
                );
            };
            self.buffer.extend_from_slice(&chunk);
        }
    }
}
