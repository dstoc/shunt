//! Shunt HTTP data contracts. Authorization and transport belong to the caller.
pub mod artifacts;
pub mod comments;
pub mod config;
pub mod context;
pub mod issues;
pub mod journals;
pub mod projects;
pub mod references;
pub mod routed;
pub mod sse;

#[cfg(test)]
mod tests;
