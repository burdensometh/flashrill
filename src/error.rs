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
    /// A conditional write observed at least one changed target. Nothing was written.
    Conflict {
        conflicts: Vec<crate::mapping::VersionConflict>,
    },
    Fault(String),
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
            Self::Conflict { .. } => 7,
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
            Self::Conflict { conflicts } => {
                write!(
                    f,
                    "conditional write rejected; {} conflicting sector(s): ",
                    conflicts.len()
                )?;
                for (index, conflict) in conflicts.iter().enumerate() {
                    if index != 0 {
                        f.write_str("; ")?;
                    }
                    write!(f, "{conflict}")?;
                }
                Ok(())
            }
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
