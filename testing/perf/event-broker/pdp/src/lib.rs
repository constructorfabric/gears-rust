// Derived from PR #6172 (eb-oop-showcase); keep on merge: the trimmed perf-pdp is the deliverable.
//! The EB performance suite's authorization policy, shipped as an
//! authz-resolver plugin gear.
//!
//! The crate's binary runs it with authz-resolver as the suite's
//! authorization plane, out of process; the broker asks it before every
//! publish and every read: who may publish which event type for whom, and
//! which events each caller may read. The rules are in `policy.rs`.

pub mod config;
pub mod gear;
pub mod policy;

pub use gear::PerfPdpGear;
pub use policy::PerfPolicy;
