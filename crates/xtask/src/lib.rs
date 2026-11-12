//! Non-shipping native tooling primitives, reusable by fixture-owning Rust hosts.
pub mod website;

pub type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;
