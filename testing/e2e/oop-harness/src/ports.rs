//! The single place loopback addresses are allocated.

use std::net::{Ipv4Addr, SocketAddr, TcpListener};

use anyhow::Result;

/// The loopback address with an OS-assigned port, for configs that let the
/// process bind (`127.0.0.1:0`) and read the bound address back from its log.
#[must_use]
pub fn ephemeral() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

/// Reserves a free loopback port and returns its address.
///
/// The probe listener is closed before returning, so the port is free for the
/// child to bind but another process could in principle take it first. Prefer
/// [`ephemeral`] plus the child's logged bound address when the config allows.
pub fn free_loopback_addr() -> Result<SocketAddr> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?)
}
