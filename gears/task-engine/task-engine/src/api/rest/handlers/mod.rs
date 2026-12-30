//! Request handlers: read the request, call one service method, write the
//! answer.

use std::sync::Arc;

use axum::Extension;
use toolkit::api::canonical_prelude::*;
use toolkit_security::SecurityContext;

use crate::gear::State;

mod queues;
mod tasks;
mod workers;

pub use queues::*;
pub use tasks::*;
pub use workers::*;

/// The services of the gear, as a handler receives them.
type Engine = Extension<Arc<State>>;

/// The caller, as the gateway authenticated it.
type Caller = Extension<SecurityContext>;
