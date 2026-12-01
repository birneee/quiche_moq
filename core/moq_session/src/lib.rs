#![doc = include_str!("../README.md")]
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
#[cfg(test)]
extern crate std;

mod cursor;
mod fetch;
mod filter;
mod intake;
mod producer;
mod serving;

pub use cursor::Cursor;
pub use fetch::{FetchIntake, FetchProgress, FetchRead, FetchRefusal, FetchServing};
pub use filter::FilterRange;
pub use intake::{cancel_abandoned, Intake, Read, Received};
pub use producer::{Produced, Producer};
pub use serving::Serving;
