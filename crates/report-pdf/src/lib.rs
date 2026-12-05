//! PDF renderer: renders report documents to PDF with Typst. Deployed once
//! with Nexus and called by the template service of each inspection
//! service, it knows nothing of templates or inspections.

pub mod config;
pub mod error;
pub mod render;
pub mod server;
