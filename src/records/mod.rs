//! Records: the rows of a collection and their REST API.

pub mod access;
pub mod api;
pub mod auth_api;
pub mod auth_hooks;
pub mod batch;
pub mod bulk;
pub mod cursor;
pub mod decimal;
pub mod expand;
pub mod files;
pub(crate) mod hook_state;
pub(crate) mod marks;
pub mod oauth2_api;
pub mod otp;
pub mod service;
pub(crate) mod spool;
pub mod store;
pub(crate) mod txtask;
pub(crate) mod unit;
pub(crate) mod upsert;
pub mod values;
