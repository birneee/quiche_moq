#![doc = include_str!("../README.md")]

mod jitter;
pub mod pacing;

pub use jitter::{Arrival, JitterBuffer};
