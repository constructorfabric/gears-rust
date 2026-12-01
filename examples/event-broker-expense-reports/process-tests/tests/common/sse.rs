//! The broker's event stream read frame by frame, behind [`super`].

use std::time::Duration;

use serde_json::Value;

use super::secrets::redact;

/// Reads SSE frames (`event: <kind>\ndata: <json>\n\n`) off a response,
/// buffering across however the socket splits them. Each frame is redacted
/// ([`redact`]) before its `data` is parsed, so a frame a test compares or
/// prints never holds a planted secret.
#[derive(Debug)]
pub struct SseFrames {
    response: reqwest::Response,
    buffer: String,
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
            buffer: String::new(),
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

    /// Reads until one whole frame is buffered, without a bound of its own.
    async fn read_frame(&mut self) -> (String, Value) {
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let block = redact(&self.buffer.drain(..end + 2).collect::<String>());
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
                    redact(&self.buffer)
                );
            };
            self.buffer.push_str(&String::from_utf8_lossy(&chunk));
        }
    }
}
