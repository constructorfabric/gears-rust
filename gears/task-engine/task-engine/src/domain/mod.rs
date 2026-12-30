//! Domain layer of the Task Engine.

pub mod authority;
pub mod authz;
pub mod canonical;
pub mod catalog;
pub mod clock;
pub mod dispatch;
pub mod error;
pub mod events;
pub mod gate;
pub mod ids;
pub mod local_client;
pub mod progress;
pub mod publication;
pub mod ready;
pub mod repos;
pub mod search;
pub mod service;
pub mod setbacks;
pub mod signals;
pub mod slots;
pub mod tasks;
pub mod timers;
pub mod waits;
