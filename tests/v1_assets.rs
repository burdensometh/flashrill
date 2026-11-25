mod common;

use std::fs;
use std::path::Path;

use common::{data, read, Workspace};
use flashrill::Controller;

fn fixture(dir: &Path, name: &str) -> Controller {
    let origin = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("samples/v1")
        .join(name);
    fs::create_dir(dir).unwrap();
    for name in ["image.bin", "journal.v1", "checkpoint.v1", "device.lock"] {
        fs::copy(origin.join(name), dir.join(name)).unwrap();
    }
    Controller::open(dir).unwrap()
}

#[test]
fn v1_assets_reopen_with_original_observables_then_accept_native_writes() {
    let work = Workspace::new();
    let clean = fixture(&work.path().join("clean"), "clean");
    assert_eq!(read(&clean, 0, 3), data(&[17, 255, 0]));
    clean.write(2, &data(&[3])).unwrap();
    clean.checkpoint().unwrap();
    assert_eq!(
        read(&Controller::open(clean.root()).unwrap(), 0, 3),
        data(&[17, 255, 3])
    );

    let trimmed = fixture(&work.path().join("trim"), "trimmed");
    assert_eq!(read(&trimmed, 0, 4), data(&[34, 0, 34, 0]));
    assert_eq!(trimmed.statistics().unwrap().trim_pages, 1);
    assert_eq!(trimmed.trim(1, 1).unwrap().removed, 0);

    let worn = fixture(&work.path().join("worn"), "worn");
    assert_eq!(worn.statistics().unwrap().erased_blocks, 2);
    assert_eq!(worn.statistics().unwrap().wear.retired, 1);
    assert_eq!(read(&worn, 0, 4), data(&[68; 4]));
}

#[test]
fn v1_unfinished_physical_samples_are_recoverable() {
    let work = Workspace::new();
    let orphan = fixture(&work.path().join("orphan"), "orphan");
    assert_eq!(orphan.statistics().unwrap().pending_programs, 1);
    assert_eq!(read(&orphan, 0, 1), data(&[17]));
    orphan.recover().unwrap();
    assert_eq!(orphan.statistics().unwrap().completed_orphans, 1);
    let erase = fixture(&work.path().join("erase"), "pending-erase");
    assert_eq!(erase.statistics().unwrap().wear.erasing, 1);
    erase.recover().unwrap();
    erase.recover().unwrap();
    assert_eq!(erase.statistics().unwrap().erased_blocks, 1);
    assert_eq!(read(&erase, 0, 4), data(&[68; 4]));
}

#[test]
fn matching_geometry_cannot_substitute_for_device_identity() {
    let work = Workspace::new();
    let left = fixture(&work.path().join("left"), "clean");
    let right = fixture(&work.path().join("right"), "trimmed");
    fs::copy(
        right.root().join("journal.v1"),
        left.root().join("journal.v1"),
    )
    .unwrap();
    assert!(Controller::open(left.root())
        .unwrap_err_message()
        .contains("identity"));
}

trait Failure<T> {
    fn unwrap_err_message(self) -> String;
}
impl<T> Failure<T> for flashrill::Result<T> {
    fn unwrap_err_message(self) -> String {
        match self {
            Ok(_) => panic!("unexpected success"),
            Err(error) => error.to_string(),
        }
    }
}
