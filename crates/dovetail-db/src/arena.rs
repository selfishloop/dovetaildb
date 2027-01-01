//! What a transaction has written, which moves from memory to a file when it is much.

use dovetail_common::spill::TemporaryFile;
use dovetail_common::Result;

/// The changes of a transaction, kept until they go to the WAL at commit. Up to this
/// size they stay in memory, larger transactions move them to a temporary file.
const WAL_ARENA_SPILL_THRESHOLD: usize = 3 * 1024 * 1024;
/// How much is collected before it is appended to the temporary file.
const WAL_ARENA_SPILL_CHUNK: usize = 256 * 1024;

/// The length of what stands before each row.
pub(crate) const HEAD: usize = 16;

#[derive(Default)]
pub(crate) struct Arena {
    /// Everything, or what comes after the first `in_file` bytes.
    pub ram: Vec<u8>,
    in_file: u64,
    file: Option<TemporaryFile>,
}

impl Arena {
    #[inline]
    pub fn len(&self) -> u64 {
        self.in_file + self.ram.len() as u64
    }

    /// Adds a change behind the others.
    #[inline]
    pub fn push(&mut self, head: &[u8; HEAD], row: &[u8]) -> Result<()> {
        let limit = match self.file {
            Some(_) => WAL_ARENA_SPILL_CHUNK,
            None => WAL_ARENA_SPILL_THRESHOLD,
        };
        if self.ram.len() + HEAD + row.len() > limit {
            self.spill()?;
        }
        self.ram.extend_from_slice(head);
        self.ram.extend_from_slice(row);
        Ok(())
    }

    /// Moves everything to the file. After an error nothing has changed.
    #[cold]
    fn spill(&mut self) -> Result<()> {
        let file = match &mut self.file {
            Some(file) => file,
            none => none.insert(TemporaryFile::new()?),
        };
        file.write_at(&self.ram, self.in_file)?;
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

    /// The changes from the first one, if they do not fit in memory.
    pub fn spilled(&mut self) -> Result<Option<impl std::io::Read + '_>> {
        if self.file.is_some() {
            self.spill()?;
        }
        Ok(self.file.as_ref().map(TemporaryFile::reader))
    }
}
