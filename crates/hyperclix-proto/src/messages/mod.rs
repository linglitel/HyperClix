//! Typed protocol messages backed by frozen `prost` schemas in `crates/hyperclix-proto/proto/`.
//!
//! All protobuf field numbers live exclusively in `crates/hyperclix-proto/proto/*.proto`.
//! Feature and session code must use the typed wrappers exposed here instead of
//! touching raw wire bytes.
pub mod audio_control;
pub mod auth;
pub mod calling;
pub mod camera;
pub mod clipboard;
pub mod data;
pub mod device;
pub mod express;
pub mod files;
pub mod lyra;
pub mod media;
pub mod mirror;
pub mod mishare;
pub mod phone;
pub mod sdk;
pub(crate) mod tlv;
pub mod upgrade;
