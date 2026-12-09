#![forbid(unsafe_code)]
//! Core path contracts, upstream fork pin validation, adapter inventory, and 3-Tier compatibility ledger.

pub mod adapters;
pub mod compat;
pub mod compat_audit;
pub mod compat_matrix;
pub mod config;
pub mod env;
pub mod oci_pin;
pub mod pins;
