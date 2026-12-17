//! Core types for tierdrop: providers, tasks, events and the adapter contract.

pub mod adapter;
pub mod adapters;
pub mod attempt;
pub mod budget;
pub mod config;
pub mod event;
pub mod fallback;
pub mod handoff;
pub mod health;
pub mod ladder;
pub mod path;
pub mod provider;
pub mod report;
pub mod runner;
pub mod task;
pub mod telemetry;
pub mod watchdog;
pub mod worktree;

pub use adapter::{Adapter, Probe};
pub use event::Event;
pub use handoff::Handoff;
pub use provider::Provider;
pub use task::Task;
