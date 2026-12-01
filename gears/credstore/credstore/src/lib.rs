#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![doc = include_str!("../README.md")]
pub mod api;
pub mod client;
pub mod config;
pub mod domain;
pub mod gear;
pub mod infra;

pub use gear::CredStoreGear;
