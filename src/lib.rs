//! Inspection report server: renders KubeEye inspection results into
//! Nexus inspection reports through configurable report templates.

pub mod config;
pub mod context;
pub mod document;
pub mod engine;
pub mod error;
pub mod pdf;
pub mod record;
pub mod schema;
pub mod server;
pub mod template;
