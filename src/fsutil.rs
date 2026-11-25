use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::{Error, Result};

pub(crate) fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(|error| Error::io("sync directory", path, error))
}

pub(crate) fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(crate) fn disk_id() -> Result<[u8; 16]> {
    let path = Path::new("/dev/urandom");
    let mut bytes = [0; 16];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|error| Error::io("read identity", path, error))?;
    Ok(bytes)
}

pub(crate) fn hex(raw: &[u8]) -> String {
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn write_new(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| Error::io("create file", path, error))
}

pub(crate) fn anonymous_scratch(directory: &Path) -> Result<File> {
    let path = directory.join(format!(".flashrill-spool-{}", hex(&disk_id()?)));
    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(|error| Error::io("open staged input", &path, error))?;
    fs::remove_file(&path).map_err(|error| Error::io("unlink staged input", &path, error))?;
    Ok(file)
}

pub(crate) struct Draft {
    pub file: File,
    path: PathBuf,
}

impl Draft {
    pub fn new(target: &Path) -> Result<Self> {
        let path = parent(target).join(format!(".flashrill-{}.tmp", hex(&disk_id()?)));
        Ok(Self {
            file: write_new(&path)?,
            path,
        })
    }

    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        self.file
            .write_all(data)
            .map_err(|error| Error::io("write draft", &self.path, error))
    }

    pub fn sync(&self) -> Result<()> {
        self.file
            .sync_all()
            .map_err(|error| Error::io("sync draft", &self.path, error))
    }

    pub fn publish(self, target: &Path) -> Result<()> {
        fs::rename(&self.path, target)
            .map_err(|error| Error::io("publish draft", target, error))?;
        sync_dir(parent(target))
    }
}

impl Drop for Draft {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
