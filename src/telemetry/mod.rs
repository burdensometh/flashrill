mod report;
mod workload;

pub(crate) use report::Counters;
pub use report::{DeviceReport, WearSummary};
pub use workload::{Timing, Workload, WorkloadReport, WorkloadStep};
