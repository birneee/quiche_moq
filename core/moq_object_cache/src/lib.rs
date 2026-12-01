#![doc = include_str!("../README.md")]
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
#[cfg(test)]
extern crate std;

mod object_cache;
mod object_ref;
#[cfg(test)]
mod tests;

pub use object_cache::{abandon, begin_or_join, count_after, fold, put_datagram, scan_objects, BeginError, JoinError, NewObject, ObjectCache};
pub use object_ref::{CachedObjectMutRef, CachedObjectRef, ObjectState};
