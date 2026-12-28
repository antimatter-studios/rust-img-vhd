//! Integration suites share one test program (rust-fs-core#544). The
//! targets that still build on their own are listed in Cargo.toml, each
//! with its reason.

mod common;

mod changelog;
mod ci_profile;
#[cfg(feature = "cli")]
mod cli_read;
#[cfg(feature = "cli")]
mod cli_set;
#[cfg(feature = "cli")]
mod cli_write;
mod corruption;
mod differencing_create;
mod every_test_file_is_built;
mod feature_gated_targets;
mod ffi_is_opt_in;
mod reference_geometry;
mod release_attestation;
mod salvage;
mod synthetic;
