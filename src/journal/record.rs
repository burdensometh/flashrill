use std::fmt;

use crate::binary::{Decode, Encode};
use crate::mapping::{MapEntry, TrimRange, MAX_BATCH_SECTORS, MAX_BATCH_TOKEN};
use crate::{Error, PageAddress, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Origin {
    Host,
    Gc,
    Wear,
    Retire,
}

impl Origin {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Host => 0,
            Self::Gc => 1,
            Self::Wear => 2,
            Self::Retire => 3,
        }
    }

    fn decode(input: &mut Decode<'_>) -> Result<Self> {
        match input.u8()? {
            0 => Ok(Self::Host),
            1 => Ok(Self::Gc),
            2 => Ok(Self::Wear),
            3 => Ok(Self::Retire),
            _ => Err(input.invalid("unknown program origin")),
        }
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Host => "host",
            Self::Gc => "gc",
            Self::Wear => "wear",
            Self::Retire => "retire",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BadReason {
    Factory,
    Operator,
    Endurance,
}

impl fmt::Display for BadReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Factory => "factory",
            Self::Operator => "operator",
            Self::Endurance => "endurance",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Program {
    pub incoming: MapEntry,
    pub previous: Option<PageAddress>,
    pub crc: u32,
    pub origin: Origin,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Record {
    Program(Program),
    ProgramDone {
        id: u64,
    },
    Abandon {
        id: u64,
        torn: bool,
    },
    Commit {
        ids: Vec<u64>,
    },
    Trim {
        start: u64,
        count: u64,
        removed: u32,
    },
    /// One atomic publication for a caller-identified batch. Every listed
    /// program must already be physically complete; the mappings and discards
    /// become visible together or not at all.
    BatchCommit {
        token: String,
        maps: Vec<MapEntry>,
        trims: Vec<TrimRange>,
    },
    Erase {
        block: u32,
        epoch: u64,
    },
    EraseDone {
        id: u64,
    },
    EraseRetry {
        id: u64,
    },
    Retire {
        block: u32,
    },
}

impl Record {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Program(_) => "program-intent",
            Self::ProgramDone { .. } => "program-done",
            Self::Abandon { .. } => "abandon",
            Self::Commit { .. } => "map-commit",
            Self::Trim { .. } => "trim",
            Self::BatchCommit { .. } => "batch-commit",
            Self::Erase { .. } => "erase-intent",
            Self::EraseDone { .. } => "erase-done",
            Self::EraseRetry { .. } => "erase-retry",
            Self::Retire { .. } => "retire",
        }
    }

    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Program(p) => format!(
                "id={} origin={} lba={} ppa={} version={} crc32c={:08x}",
                p.incoming.program_id,
                p.origin,
                p.incoming.lba,
                p.incoming.address,
                p.incoming.logical_version,
                p.crc
            ),
            Self::ProgramDone { id } | Self::EraseDone { id } | Self::EraseRetry { id } => {
                format!("id={id}")
            }
            Self::Abandon { id, torn } => format!("id={id} torn={torn}"),
            Self::Commit { ids } => format!(
                "count={} first_id={} last_id={}",
                ids.len(),
                ids[0],
                ids[ids.len() - 1]
            ),
            Self::BatchCommit { token, maps, trims } => format!(
                "token={token} maps={} trims={} removed={}",
                maps.len(),
                trims.len(),
                trims.iter().map(|trim| trim.removed as u64).sum::<u64>()
            ),
            Self::Trim {
                start,
                count,
                removed,
            } => format!("start={start} count={count} removed={removed}"),
            Self::Erase { block, epoch } => format!("block={block} old_epoch={epoch}"),
            Self::Retire { block } => format!("block={block}"),
        }
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let mut out = Encode::default();
        let code = match self {
            Self::Program(_) => 1,
            Self::ProgramDone { .. } => 2,
            Self::Abandon { .. } => 3,
            Self::Commit { .. } => 4,
            Self::Trim { .. } => 5,
            Self::Erase { .. } => 6,
            Self::EraseDone { .. } => 7,
            Self::Retire { .. } => 8,
            Self::EraseRetry { .. } => 9,
            Self::BatchCommit { .. } => 10,
        };
        out.u8(code);
        match self {
            Self::Program(p) => {
                p.incoming.encode(&mut out);
                out.u8(u8::from(p.previous.is_some()));
                if let Some(ppa) = p.previous {
                    ppa.encode(&mut out);
                }
                out.u32(p.crc);
                out.u8(p.origin.index() as u8);
            }
            Self::ProgramDone { id } | Self::EraseDone { id } | Self::EraseRetry { id } => {
                out.u64(*id)
            }
            Self::Abandon { id, torn } => {
                out.u64(*id);
                out.u8(u8::from(*torn));
            }
            Self::Commit { ids } => {
                out.count(ids.len())?;
                for id in ids {
                    out.u64(*id);
                }
            }
            Self::Trim {
                start,
                count,
                removed,
            } => {
                out.u64(*start);
                out.u64(*count);
                out.u32(*removed);
            }
            Self::Erase { block, epoch } => {
                out.u32(*block);
                out.u64(*epoch);
            }
            Self::Retire { block } => out.u32(*block),
            Self::BatchCommit { token, maps, trims } => {
                out.count(token.len())?;
                out.bytes(token.as_bytes());
                out.count(maps.len())?;
                for entry in maps {
                    entry.encode(&mut out);
                }
                out.count(trims.len())?;
                for trim in trims {
                    trim.encode(&mut out);
                }
            }
        }
        Ok(out.0)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut input = Decode::new(bytes, "journal event");
        let record = match input.u8()? {
            1 => {
                let incoming = MapEntry::decode(&mut input)?;
                let previous = match input.u8()? {
                    0 => None,
                    1 => Some(PageAddress::decode(&mut input)?),
                    _ => return Err(input.invalid("unknown prior address tag")),
                };
                let crc = input.u32()?;
                let origin = Origin::decode(&mut input)?;
                Self::Program(Program {
                    incoming,
                    previous,
                    crc,
                    origin,
                })
            }
            2 => Self::ProgramDone { id: input.u64()? },
            3 => {
                let id = input.u64()?;
                let torn = match input.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(input.invalid("unknown abandon cause")),
                };
                Self::Abandon { id, torn }
            }
            4 => {
                let count = input.count(MAX_BATCH_SECTORS, 8)?;
                if count == 0 {
                    return Err(input.invalid("empty logical commit"));
                }
                let ids = (0..count)
                    .map(|_| input.u64())
                    .collect::<Result<Vec<_>>>()?;
                Self::Commit { ids }
            }
            5 => Self::Trim {
                start: input.u64()?,
                count: input.u64()?,
                removed: input.u32()?,
            },
            6 => Self::Erase {
                block: input.u32()?,
                epoch: input.u64()?,
            },
            7 => Self::EraseDone { id: input.u64()? },
            8 => Self::Retire {
                block: input.u32()?,
            },
            9 => Self::EraseRetry { id: input.u64()? },
            10 => {
                let length = input.count(MAX_BATCH_TOKEN, 1)?;
                let token = std::str::from_utf8(input.bytes(length)?)
                    .map_err(|_| input.invalid("batch token is not UTF-8"))?
                    .to_owned();
                if token.is_empty() {
                    return Err(input.invalid("empty batch token"));
                }
                let maps = decode_entries(&mut input)?;
                let count = input.count(MAX_BATCH_SECTORS, 20)?;
                let mut trims = Vec::with_capacity(count);
                for _ in 0..count {
                    trims.push(TrimRange::decode(&mut input)?);
                }
                if maps.is_empty() && trims.is_empty() {
                    return Err(input.invalid("empty batch commit"));
                }
                Self::BatchCommit { token, maps, trims }
            }
            _ => return Err(Error::Corrupt("unknown journal event type".into())),
        };
        input.finish()?;
        Ok(record)
    }
}

fn decode_entries(input: &mut Decode<'_>) -> Result<Vec<MapEntry>> {
    // MapEntry encodes to 28 bytes; a shorter remainder cannot hold the item.
    let count = input.count(MAX_BATCH_SECTORS, 28)?;
    (0..count).map(|_| MapEntry::decode(input)).collect()
}
