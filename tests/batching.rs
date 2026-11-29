mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use common::{data, read, Workspace};
use flashrill::{Boundary, Checkpoint, Controller, Error, Result};

/// A checkpoint that fails once, at the first boundary whose detail contains
/// the given needle, then behaves normally.
struct FailOnce {
    boundary: Boundary,
    needle: &'static str,
    fired: AtomicU64,
}

impl FailOnce {
    fn new(boundary: Boundary, needle: &'static str) -> Self {
        Self {
            boundary,
            needle,
            fired: AtomicU64::new(0),
        }
    }
}

impl Checkpoint for FailOnce {
    fn hit(&self, boundary: Boundary, detail: &str) -> Result<()> {
        if boundary == self.boundary
            && detail.contains(self.needle)
            && self.fired.swap(1, Ordering::SeqCst) == 0
        {
            return Err(Error::Fault(format!(
                "injected stop at {} ({detail})",
                boundary.name()
            )));
        }
        Ok(())
    }
}

/// Counts how often each durable barrier is reached so a test can prove that
/// a multi-sector write uses a fixed number of synchronizations.
#[derive(Default)]
struct Counting {
    page_sync: AtomicU64,
    journal_sync: AtomicU64,
    program_header: AtomicU64,
}

impl Checkpoint for Counting {
    fn hit(&self, boundary: Boundary, _detail: &str) -> Result<()> {
        match boundary {
            Boundary::BeforePageSync => {
                self.page_sync.fetch_add(1, Ordering::Relaxed);
            }
            Boundary::BeforeJournalSync => {
                self.journal_sync.fetch_add(1, Ordering::Relaxed);
            }
            Boundary::ProgramHeader => {
                self.program_header.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        Ok(())
    }
}

#[test]
fn multi_sector_write_uses_fixed_three_synchronization_barriers() {
    let work = Workspace::new();
    let counters = Arc::new(Counting::default());
    let controller = work
        .format()
        .with_checkpoints(Counters(counters.clone()));

    for sectors in [1usize, 2, 4, 8] {
        counters.page_sync.store(0, Ordering::Relaxed);
        counters.journal_sync.store(0, Ordering::Relaxed);
        counters.program_header.store(0, Ordering::Relaxed);

        let colors: Vec<u8> = (0..sectors as u8).map(|i| i.wrapping_add(1)).collect();
        let receipt = controller.write(0, &data(&colors)).unwrap();
        assert_eq!(receipt.entries.len(), sectors);

        // One media flush covers the whole span regardless of its length.
        assert_eq!(
            counters.page_sync.load(Ordering::Relaxed),
            1,
            "image sync count for {sectors} sectors"
        );
        // One barrier for the intents, one for the done frames plus the
        // atomic map commit.
        assert_eq!(
            counters.journal_sync.load(Ordering::Relaxed),
            2,
            "journal sync count for {sectors} sectors"
        );
        // Every sector still transfers its own header and payload.
        assert_eq!(
            counters.program_header.load(Ordering::Relaxed),
            sectors as u64
        );
    }

    // The final value is the last full span; reopen and verify durability.
    let reopened = Controller::open(work.device()).unwrap();
    let last: Vec<u8> = (0..8u8).map(|i| i.wrapping_add(1)).collect();
    assert_eq!(read(&reopened, 0, 8), data(&last));
}

#[test]
fn acknowledged_write_reopens_as_the_complete_new_span() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.write(0, &data(&[9, 8, 7, 6])).unwrap();
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(read(&reopened, 0, 4), data(&[9, 8, 7, 6]));
    let stats = reopened.statistics().unwrap();
    // All eight programmed pages count in the numerator, only the two
    // acknowledged host writes (8 sectors) enter the denominator.
    assert_eq!(stats.programmed_bytes, 8 * 512);
    assert_eq!(stats.host_bytes, 8 * 512);
    assert_eq!(stats.completed_orphans, 0);
}

#[test]
fn stopping_before_media_sync_keeps_the_whole_old_span() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    let failing = controller
        .clone()
        .with_checkpoints(FailOnce::new(Boundary::BeforePageSync, "program="));
    assert!(matches!(
        failing.write(0, &data(&[9, 8, 7, 6])),
        Err(Error::Fault(_))
    ));
    // Reopening as a fresh process models power loss after partial writes.
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(read(&reopened, 0, 4), data(&[1, 2, 3, 4]));
    // The intents were durable, so reconciliation accounts the orphan pages.
    assert!(reopened.statistics().unwrap().pending_programs >= 1);
    reopened.recover().unwrap();
    let stats = reopened.statistics().unwrap();
    assert_eq!(stats.host_bytes, 4 * 512);
    assert_eq!(stats.completed_orphans, 4);
    // After reconciliation a retry writes and publishes the full new span.
    reopened.write(0, &data(&[9, 8, 7, 6])).unwrap();
    assert_eq!(read(&reopened, 0, 4), data(&[9, 8, 7, 6]));
}

#[test]
fn stopping_between_media_and_commit_leaves_old_data_then_orphans() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    // After the shared media flush every page is complete, but the map commit
    // has not been written, so the logical mapping must still show old values.
    let failing = controller
        .clone()
        .with_checkpoints(FailOnce::new(Boundary::AfterPageSync, "program="));
    assert!(matches!(
        failing.write(0, &data(&[9, 8, 7, 6])),
        Err(Error::Fault(_))
    ));
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(read(&reopened, 0, 4), data(&[1, 2, 3, 4]));
    assert_eq!(reopened.statistics().unwrap().pending_programs, 4);
    reopened.recover().unwrap();
    let stats = reopened.statistics().unwrap();
    assert_eq!(stats.host_bytes, 4 * 512);
    assert_eq!(stats.completed_orphans, 4);
    assert_eq!(read(&reopened, 0, 4), data(&[1, 2, 3, 4]));
}

#[test]
fn stopping_at_map_commit_never_publishes_half_the_batch() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    let failing = controller.clone().with_checkpoints(FailOnce::new(
        Boundary::BeforeJournalSync,
        "kind=map-commit",
    ));
    assert!(matches!(
        failing.write(0, &data(&[9, 8, 7, 6])),
        Err(Error::Fault(_))
    ));
    let reopened = Controller::open(work.device()).unwrap();
    // No sector of the uncommitted span may become visible.
    assert_eq!(read(&reopened, 0, 4), data(&[1, 2, 3, 4]));
    reopened.recover().unwrap();
    assert_eq!(reopened.statistics().unwrap().host_bytes, 4 * 512);
    assert_eq!(reopened.statistics().unwrap().completed_orphans, 4);
}

#[test]
fn failed_batch_rolls_back_the_handle_and_a_retry_succeeds() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    let failing = controller
        .clone()
        .with_checkpoints(FailOnce::new(Boundary::BeforePageSync, "program="));
    assert!(matches!(
        failing.write(0, &data(&[9, 8, 7, 6])),
        Err(Error::Fault(_))
    ));
    // A fresh process view reconciles the durable evidence; the failed handle
    // restored its own in-memory LSN and mapping to the durable prefix.
    let reopened = Controller::open(work.device()).unwrap();
    reopened.recover().unwrap();
    reopened.write(0, &data(&[5, 5, 5, 5])).unwrap();
    assert_eq!(read(&reopened, 0, 4), data(&[5, 5, 5, 5]));
    let again = Controller::open(work.device()).unwrap();
    assert_eq!(read(&again, 0, 4), data(&[5, 5, 5, 5]));
}

struct Counters(Arc<Counting>);

impl Checkpoint for Counters {
    fn hit(&self, boundary: Boundary, detail: &str) -> Result<()> {
        self.0.hit(boundary, detail)
    }
}
