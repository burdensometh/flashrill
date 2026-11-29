use std::{
    fmt, io,
    path::{Path, PathBuf},
};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io {
        operation: &'static str,
        file: PathBuf,
        source: io::Error,
    },
    Invalid(String),
    Corrupt(String),
    NoSpace {
        requested: usize,
        available: usize,
        reserve: usize,
    },
    BadPage {
        lba: u64,
        ppa: crate::PageAddress,
        detail: String,
    },
    Fault(String),
    /// The requested start watermark precedes the oldest provable journal
    /// history (the checkpoint/compaction base). A partial log cannot prove a
    /// complete delta, so the replica must be rebuilt with a full transfer.
    ReplicationGap {
        requested: u64,
        oldest: u64,
    },
}

impl Error {
    pub(crate) fn io(operation: &'static str, file: &Path, source: io::Error) -> Self {
        Self::Io {
            operation,
            file: file.to_owned(),
            source,
        }
    }

    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Io { .. } => 1,
            Self::Invalid(_) => 2,
            Self::Corrupt(_) => 3,
            Self::NoSpace { .. } => 4,
            Self::BadPage { .. } => 5,
            Self::Fault(_) => 6,
            Self::ReplicationGap { .. } => 7,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                operation,
                file,
                source,
            } => write!(f, "{operation} {}: {source}", file.display()),
            Self::Invalid(message) | Self::Corrupt(message) | Self::Fault(message) => {
                f.write_str(message)
            }
            Self::NoSpace {
                requested,
                available,
                reserve,
            } => write!(
                f,
                "need {requested} pages; available={available} protected_reserve={reserve}"
            ),
            Self::BadPage { lba, ppa, detail } => write!(f, "LBA {lba} at {ppa}: {detail}"),
            Self::ReplicationGap { requested, oldest } => write!(
                f,
                "incremental replication from LSN {requested} is not provable: oldest retained \
                 journal history begins at LSN {oldest}; perform a full replica rebuild"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
