#[cfg(feature = "axum")]
pub mod axum_adapter;
mod client;
mod message;
mod stream;
mod tunnel;

pub use client::{
    DEFAULT_CLOSE_TIMEOUT, DEFAULT_MAX_FRAME_SIZE, DEFAULT_MAX_MESSAGE_SIZE, WebSocketConfig,
    WebSocketHandshake,
};
pub use message::{WebSocketCloseFrame, WebSocketMessage, WebSocketReceiver, WebSocketSink};
pub use stream::{FromWebSocketMessage, WebSocketSender, WebSocketStream, WebSocketStreamReceiver};
pub use tunnel::{
    TUNNEL_BUFFER_BYTES, TunnelAttach, TunnelAttachReceiver, TunnelAttacher, TunnelEnd,
    TunnelEndReason, TunnelIo, TunnelOwner, WebSocketTunnel, WebSocketTunnelSlot,
    WebSocketUpgradeError,
};
