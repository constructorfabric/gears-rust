//! The termination signals a run ends on.

use std::future::Future;

/// A termination signal the run handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// SIGINT; on Windows, Ctrl-C and Ctrl-Break.
    Interrupt,
    /// SIGTERM.
    Terminate,
    /// SIGHUP.
    Hangup,
}

impl Signal {
    /// The signal's number, the same on Linux and macOS.
    #[must_use]
    pub const fn number(self) -> i32 {
        match self {
            Self::Interrupt => 2,
            Self::Terminate => 15,
            Self::Hangup => 1,
        }
    }
}

/// Yields each termination signal the process receives.
///
/// Once installed, a handled signal no longer ends the process on its own,
/// even after this value is dropped (tokio never unregisters a handler): the
/// holder races its work against [`Signals::recv`].
#[derive(Debug)]
pub struct Signals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    hangup: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
}

impl Signals {
    /// Installs the handlers: SIGINT, SIGTERM and SIGHUP on Unix, Ctrl-C and
    /// Ctrl-Break on Windows.
    ///
    /// # Errors
    ///
    /// The OS error when a handler cannot be registered.
    ///
    /// # Panics
    ///
    /// When called outside a tokio runtime with its I/O driver enabled.
    #[cfg(unix)]
    pub fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    /// Installs the handlers: SIGINT, SIGTERM and SIGHUP on Unix, Ctrl-C and
    /// Ctrl-Break on Windows.
    ///
    /// # Errors
    ///
    /// The OS error when a handler cannot be registered.
    ///
    /// # Panics
    ///
    /// When called outside a tokio runtime with its I/O driver enabled.
    #[cfg(windows)]
    pub fn install() -> std::io::Result<Self> {
        use tokio::signal::windows::{ctrl_break, ctrl_c};
        Ok(Self {
            ctrl_c: ctrl_c()?,
            ctrl_break: ctrl_break()?,
        })
    }

    /// The next signal received. It never ends without one: the handlers
    /// stay registered for as long as `self` lives.
    #[cfg(unix)]
    pub async fn recv(&mut self) -> Signal {
        let Self {
            interrupt,
            terminate,
            hangup,
        } = self;
        tokio::select! {
            signal = Self::named(interrupt.recv(), Signal::Interrupt) => signal,
            signal = Self::named(terminate.recv(), Signal::Terminate) => signal,
            signal = Self::named(hangup.recv(), Signal::Hangup) => signal,
        }
    }

    /// The next signal received. It never ends without one: the handlers
    /// stay registered for as long as `self` lives.
    #[cfg(windows)]
    pub async fn recv(&mut self) -> Signal {
        let Self { ctrl_c, ctrl_break } = self;
        tokio::select! {
            signal = Self::named(ctrl_c.recv(), Signal::Interrupt) => signal,
            signal = Self::named(ctrl_break.recv(), Signal::Interrupt) => signal,
        }
    }

    /// `signal` once `received` yields. A stream that ended (`None`) waits
    /// forever instead, so it never wins the race: tokio's `recv` returns
    /// `Option` but never yields `None`.
    async fn named(received: impl Future<Output = Option<()>>, signal: Signal) -> Signal {
        if received.await.is_none() {
            std::future::pending::<()>().await;
        }
        signal
    }
}
