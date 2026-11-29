use std::ffi::OsString;
use std::iter::Peekable;
use std::path::PathBuf;
use std::str::FromStr;

use flashrill::{Error, Result};

pub(super) struct Arguments(Peekable<std::vec::IntoIter<OsString>>);

impl Arguments {
    pub(super) fn new(input: Vec<OsString>) -> Self {
        Self(input.into_iter().peekable())
    }

    pub(super) fn peek_word(&mut self) -> Option<&str> {
        self.0.peek().and_then(|word| word.to_str())
    }

    pub(super) fn skip(&mut self) {
        self.0.next();
    }

    fn next(&mut self, label: &str) -> Result<OsString> {
        self.0
            .next()
            .ok_or_else(|| Error::Invalid(format!("missing {label}")))
    }

    pub(super) fn path(&mut self, label: &str) -> Result<PathBuf> {
        let raw = self.next(label)?;
        if raw.is_empty() {
            return Err(Error::Invalid(format!("empty {label}")));
        }
        Ok(raw.into())
    }

    pub(super) fn word(&mut self, label: &str) -> Result<String> {
        self.next(label)?
            .into_string()
            .map_err(|_| Error::Invalid(format!("{label} must be UTF-8")))
    }

    pub(super) fn maybe_word(&mut self) -> Result<Option<String>> {
        if self.0.peek().is_some() {
            self.word("argument").map(Some)
        } else {
            Ok(None)
        }
    }

    pub(super) fn number<T: FromStr>(&mut self, label: &str) -> Result<T> {
        let raw = self.word(label)?;
        raw.parse()
            .map_err(|_| Error::Invalid(format!("invalid {label} {raw:?}")))
    }

    pub(super) fn maybe_number<T: FromStr>(&mut self, label: &str) -> Result<Option<T>> {
        if self.0.peek().is_some() {
            self.number(label).map(Some)
        } else {
            Ok(None)
        }
    }

    pub(super) fn end(&mut self) -> Result<()> {
        if let Some(unexpected) = self.0.next() {
            return Err(Error::Invalid(format!(
                "unexpected argument {unexpected:?}"
            )));
        }
        Ok(())
    }
}
