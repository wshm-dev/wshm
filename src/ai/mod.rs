pub mod backend;
pub mod cli;
pub mod client;
pub mod diff;
pub mod guard;
pub mod local;
pub mod markdown;
pub mod output;
pub mod prompts;
pub mod related;
pub mod schemas;
pub mod untrusted;

#[cfg(test)]
mod injection_tests;

pub use backend::AiBackend;
