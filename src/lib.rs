//! stilebase-gate: Stilebase's gate as a reverse proxy in front of a whole site (spec/SPEC.md, section 12).

pub mod address;
pub mod config;
pub mod gate;
pub mod health;
pub mod install;
pub mod keys;
pub mod limits;
pub mod places;
pub mod protocol;
pub mod proxy;
pub mod secrets;
pub mod signing;

#[cfg(test)]
mod conformance;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
