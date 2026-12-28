//! Collections: user-defined tables with typed fields and API rules.

pub mod api;
pub mod constraints;
mod drift;
#[cfg(test)]
mod fixed_statements;
pub mod generated;
pub mod indexes;
pub mod lock;
pub mod model;
pub mod schema;
pub mod store;
pub mod system;
pub mod time_series;
pub mod tx;
pub mod validate;
pub mod view;
