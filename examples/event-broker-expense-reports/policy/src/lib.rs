//! The expense-reports example's authorization policy, shipped as an
//! authz-resolver plugin gear.
//!
//! The crate's binary runs it with authz-resolver as the example's
//! authorization plane, out of process; the broker and the reports service ask
//! it before every publish and every read: who may publish which event type for
//! whom, and which events each caller may read. The rules are in `policy.rs`.

pub mod config;
pub mod gear;
pub mod policy;

pub use gear::ExpensePdpGear;
pub use policy::ExpensePolicy;
