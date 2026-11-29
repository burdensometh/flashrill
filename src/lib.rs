#![forbid(unsafe_code)]

pub mod allocator;
pub mod controller;
pub mod journal;
pub mod mapping;
pub mod media;
pub mod reclaim;
pub mod telemetry;

mod binary;
mod error;
mod fault;
mod fsutil;

pub use controller::Controller;
pub use error::{Error, Result};
pub use fault::{Boundary, Checkpoint, FileGates, MediaTransfer, NoFaults, TransferKind};
pub use mapping::DataClass;
pub use media::{FormatOptions, Geometry, PageAddress};
