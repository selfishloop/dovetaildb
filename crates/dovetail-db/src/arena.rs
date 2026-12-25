//! Memory for the rows of a transaction, which moves to a file when there are many.

use dovetail_common::spill::temporary_file;
use dovetail_common::Result;

/// The rows that a transaction has written, kept until they go to the WAL at commit. Up to this
/// size they stay in memory, larger transactions move them to a temporary file.
const WAL_ARENA_SPILL_THRESHOLD: usize = 2 * 1024 * 1024;
/// How much is collected before it is appended to the temporary file.
const WAL_ARENA_SPILL_CHUNK: usize = 256 * 1024;

#[derive(Default)]
pub(crate) struct Arena {
    /// Everything, or what comes after the first `in_file` bytes.
    pub ram: Vec<u8>,
    in_file: u64,
    file: Option<std::fs::File>,
}

impl Arena {
    #[inline]
    pub fn len(&self) -> u64 {
        self.in_file + self.ram.len() as u64
    }

    /// Adds a row behind the others and returns its length.
    #[inline]
    pub fn push(&mut self, bytes: &[u8]) -> Result<u32> {
        let limit = match self.file {
            Some(_) => WAL_ARENA_SPILL_CHUNK,
            None => WAL_ARENA_SPILL_THRESHOLD,
        };
        if self.ram.len() + bytes.len() > limit {
            self.spill()?;
        }
        self.ram.extend_from_slice(bytes);
        Ok(bytes.len() as u32)
    }

    /// Moves everything to the file. After an error nothing has changed.
    #[cold]
    fn spill(&mut self) -> Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        if self.file.is_none() {
            self.file = Some(temporary_file()?);
        }
        let file = self.file.as_mut().unwrap();
        file.seek(SeekFrom::Start(self.in_file))?;
        file.write_all(&self.ram)?;
        self.in_file += self.ram.len() as u64;
        if self.ram.capacity() > 2 * WAL_ARENA_SPILL_CHUNK {
            self.ram = Vec::new();
        }
        self.ram.clear();
        Ok(())
    }

    pub fn truncate(&mut self, new_len: u64) {
        self.ram.truncate(new_len.saturating_sub(self.in_file) as usize);
        self.in_file = self.in_file.min(new_len);
    }

    /// The file, positioned at its start, if the rows do not fit in memory.
    pub fn spilled(&mut self) -> Result<Option<&std::fs::File>> {
        use std::io::{Seek, SeekFrom};
        if self.file.is_none() {
            return Ok(None);
        }
        self.spill()?;
        let file = self.file.as_mut().unwrap();
        file.seek(SeekFrom::Start(0))?;
        Ok(Some(file))
    }
}
