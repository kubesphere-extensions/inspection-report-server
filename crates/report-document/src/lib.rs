//! The report document: what a report template renders, what the console
//! shows and what the PDF renderer exports. It is the contract between the
//! template service, the console and the PDF renderer, which are released
//! apart, along with the checks both services apply to its PDF options.

pub mod document;
pub mod logo;
pub mod paper;
pub mod request;

pub use document::*;
