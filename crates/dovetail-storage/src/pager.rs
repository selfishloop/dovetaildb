use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use dovetail_common::{
    aead_poly1305_tag, chacha20_poly1305_decrypt_in_place, chacha20_poly1305_encrypt_in_place,
    DovetailError, Lsn, PageId, Result, TableId, TxnId,
};

use crate::page::{Page, PageType, PAGE_SIZE};

const MAGIC: &[u8; 8] = b"DOVETAIL";
const FORMAT_VERSION: u32 = 1;
/// Encrypted on-disk frame size for pages >= 1: 12B nonce + 16384B ciphertext + 16B Poly1305 tag.
const ENCRYPTED_PAGE_DISK_SIZE: usize = 12 + PAGE_SIZE + 16;

#[derive(Debug, Clone)]
pub struct MetaHeader {
    pub page_count: u32,
    pub free_list_head: PageId,
    pub catalog_root_page: PageId,
    pub checkpoint_lsn: Lsn,
    pub next_txn_id: TxnId,
    pub next_table_id: TableId,
    pub encrypted: bool,
    pub nonce_counter: u64,
}

impl Default for MetaHeader {
    fn default() -> Self {
        Self {
            page_count: 1, // page 0 is the meta page itself
            free_list_head: 0,
            catalog_root_page: 0,
            checkpoint_lsn: 0,
            next_txn_id: 1,
            next_table_id: 1,
            encrypted: false,
            nonce_counter: 1,
        }
    }
}

impl MetaHeader {
    fn encode_into(&self, page: &mut Page, key: Option<&[u8; 32]>) {
        page.data.fill(0);
        page.data[4..12].copy_from_slice(MAGIC);
        page.data[12..16].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        page.data[16..20].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
        page.data[20..24].copy_from_slice(&self.page_count.to_le_bytes());
        page.data[24..28].copy_from_slice(&self.free_list_head.to_le_bytes());
        page.data[28..32].copy_from_slice(&self.catalog_root_page.to_le_bytes());
        page.data[32..40].copy_from_slice(&self.checkpoint_lsn.to_le_bytes());
        page.data[40..48].copy_from_slice(&self.next_txn_id.to_le_bytes());
        page.data[48..52].copy_from_slice(&self.next_table_id.to_le_bytes());
        page.data[52] = self.encrypted as u8;
        page.data[53..61].copy_from_slice(&self.nonce_counter.to_le_bytes());
        if self.encrypted {
            if let Some(k) = key {
                let tag = aead_poly1305_tag(k, &[0u8; 12], &page.data[4..61], b"DOVETAIL-KEY-CHECK");
                page.data[61..77].copy_from_slice(&tag);
            }
        }
        page.update_checksum();
    }

    fn decode(page: &Page, key: Option<&[u8; 32]>) -> Result<Self> {
        page.verify_checksum()?;
        if &page.data[4..12] != MAGIC {
            return Err(DovetailError::Corruption(
                "Invalid database magic header (not a DovetailDB file)".into(),
            ));
        }
        let version = u32::from_le_bytes(page.data[12..16].try_into().unwrap());
        if version != FORMAT_VERSION {
            return Err(DovetailError::Corruption(format!(
                "Unsupported format version: {}",
                version
            )));
        }
        let page_size = u32::from_le_bytes(page.data[16..20].try_into().unwrap()) as usize;
        if page_size != PAGE_SIZE {
            return Err(DovetailError::Corruption(format!(
                "Page size mismatch: file has {}, engine expects {}",
                page_size, PAGE_SIZE
            )));
        }
        let encrypted = page.data[52] != 0;
        let nonce_counter = u64::from_le_bytes(page.data[53..61].try_into().unwrap()).max(1);
        match (encrypted, key) {
            (true, None) => {
                return Err(DovetailError::Corruption(
                    "Database is encrypted; encryption_key is required".into(),
                ));
            }
            (false, Some(_)) => {
                return Err(DovetailError::InvalidArgument(
                    "Database is not encrypted, but an encryption_key was provided".into(),
                ));
            }
            (true, Some(k)) => {
                let expected_tag =
                    aead_poly1305_tag(k, &[0u8; 12], &page.data[4..61], b"DOVETAIL-KEY-CHECK");
                if !dovetail_common::crypto::constant_time_eq_16(
                    &expected_tag,
                    page.data[61..77].try_into().unwrap(),
                ) {
                    return Err(DovetailError::Corruption(
                        "Invalid encryption key (key verification tag mismatch)".into(),
                    ));
                }
            }
            (false, None) => {}
        }
        Ok(Self {
            page_count: u32::from_le_bytes(page.data[20..24].try_into().unwrap()),
            free_list_head: u32::from_le_bytes(page.data[24..28].try_into().unwrap()),
            catalog_root_page: u32::from_le_bytes(page.data[28..32].try_into().unwrap()),
            checkpoint_lsn: u64::from_le_bytes(page.data[32..40].try_into().unwrap()),
            next_txn_id: u64::from_le_bytes(page.data[40..48].try_into().unwrap()),
            next_table_id: u32::from_le_bytes(page.data[48..52].try_into().unwrap()),
            encrypted,
            nonce_counter,
        })
    }
}

/// Lock-free positional file I/O (pread/pwrite on Unix, seek_read/seek_write on Windows).
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> Result<()> {
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;

    while !buf.is_empty() {
        #[cfg(windows)]
        let n = file.seek_read(buf, offset)?;
        #[cfg(unix)]
        let n = file.read_at(buf, offset)?;

        if n == 0 {
            return Err(DovetailError::Corruption(format!(
                "Unexpected EOF reading page at offset {}",
                offset
            )));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> Result<()> {
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;

    while !buf.is_empty() {
        #[cfg(windows)]
        let n = file.seek_write(buf, offset)?;
        #[cfg(unix)]
        let n = file.write_at(buf, offset)?;

        if n == 0 {
            return Err(DovetailError::Io(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write page bytes",
            )));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// 16KB File-backed Pager supporting concurrent lock-free positional page reads and writes,
/// with optional transparent ChaCha20-Poly1305 AEAD encryption at rest.
pub struct Pager {
    path: PathBuf,
    file: File,
    meta: Mutex<MetaHeader>,
    encryption_key: Option<[u8; 32]>,
    nonce_gen: AtomicU64,
}

impl Pager {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_key(path, None)
    }

    pub fn open_with_key(
        path: impl AsRef<Path>,
        encryption_key: Option<[u8; 32]>,
    ) -> Result<Self> {
        Self::open_with_options(path, encryption_key, false)
    }

    pub fn open_with_options(
        path: impl AsRef<Path>,
        encryption_key: Option<[u8; 32]>,
        read_only: bool,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = if read_only {
            OpenOptions::new().read(true).open(&path)?
        } else {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&path)?
        };

        let file_len = file.metadata()?.len();
        let meta = if file_len == 0 {
            if read_only {
                return Err(DovetailError::Corruption(
                    "Cannot open empty database file in read-only mode".into(),
                ));
            }
            let mut meta = MetaHeader::default();
            meta.encrypted = encryption_key.is_some();
            let mut page = Page::new();
            meta.encode_into(&mut page, encryption_key.as_ref());
            write_all_at(&file, &page.data, 0)?;
            file.sync_data()?;
            meta
        } else {
            if file_len < PAGE_SIZE as u64 {
                return Err(DovetailError::Corruption(
                    "Database file is smaller than 1 page".into(),
                ));
            }
            let mut page = Page::new();
            read_exact_at(&file, &mut page.data, 0)?;
            MetaHeader::decode(&page, encryption_key.as_ref())?
        };

        // Jump nonce counter forward across restarts to guarantee strict uniqueness even after uncheckpointed crashes.
        let initial_nonce = meta.nonce_counter.saturating_add(1_000_000);

        Ok(Self {
            path,
            file,
            meta: Mutex::new(meta),
            encryption_key,
            nonce_gen: AtomicU64::new(initial_nonce),
        })
    }

    #[inline]
    fn page_disk_offset(&self, page_id: PageId) -> u64 {
        if self.encryption_key.is_some() {
            (PAGE_SIZE as u64) + ((page_id - 1) as u64) * (ENCRYPTED_PAGE_DISK_SIZE as u64)
        } else {
            (page_id as u64) * (PAGE_SIZE as u64)
        }
    }

    pub fn is_encrypted(&self) -> bool {
        self.encryption_key.is_some()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn meta_snapshot(&self) -> MetaHeader {
        self.meta.lock().unwrap().clone()
    }

    pub fn update_meta<F>(&self, f: F) -> Result<()>
    where
        F: FnOnce(&mut MetaHeader),
    {
        let mut meta = self.meta.lock().unwrap();
        f(&mut meta);
        meta.nonce_counter = self.nonce_gen.load(Ordering::Acquire);
        let mut page = Page::new();
        meta.encode_into(&mut page, self.encryption_key.as_ref());
        write_all_at(&self.file, &page.data, 0)?;
        Ok(())
    }

    /// Reads a 16KB page directly via positional I/O, decrypting & authenticating with
    /// ChaCha20-Poly1305 when encrypted, and verifies its CRC32C checksum.
    pub fn read_page(&self, page_id: PageId, out: &mut Page) -> Result<()> {
        if page_id == 0 {
            return Err(DovetailError::InvalidArgument(
                "Cannot read page 0 (meta page) as a data page".into(),
            ));
        }
        let offset = self.page_disk_offset(page_id);
        if let Some(ref key) = self.encryption_key {
            let mut disk = vec![0u8; ENCRYPTED_PAGE_DISK_SIZE];
            read_exact_at(&self.file, &mut disk, offset)?;
            let nonce: [u8; 12] = disk[0..12].try_into().unwrap();
            let stored_pid = u32::from_le_bytes(nonce[0..4].try_into().unwrap());
            if stored_pid != page_id {
                return Err(DovetailError::Corruption(format!(
                    "Encrypted page relocation detected: expected page {}, header has {}",
                    page_id, stored_pid
                )));
            }
            let tag: [u8; 16] = disk[12 + PAGE_SIZE..ENCRYPTED_PAGE_DISK_SIZE]
                .try_into()
                .unwrap();
            let ct = &mut disk[12..12 + PAGE_SIZE];
            chacha20_poly1305_decrypt_in_place(key, &nonce, &nonce, ct, &tag)?;
            out.data.copy_from_slice(ct);
        } else {
            read_exact_at(&self.file, &mut out.data, offset)?;
        }
        out.verify_checksum()?;
        Ok(())
    }

    /// Updates the page's CRC32C checksum, encrypts with ChaCha20-Poly1305 if enabled,
    /// and writes it via positional I/O.
    pub fn write_page(&self, page_id: PageId, page: &mut Page) -> Result<()> {
        if page_id == 0 {
            return Err(DovetailError::InvalidArgument(
                "Cannot overwrite page 0 via write_page; use update_meta".into(),
            ));
        }
        page.update_checksum();
        let offset = self.page_disk_offset(page_id);
        if let Some(ref key) = self.encryption_key {
            let gen = self.nonce_gen.fetch_add(1, Ordering::AcqRel);
            let mut nonce = [0u8; 12];
            nonce[0..4].copy_from_slice(&page_id.to_le_bytes());
            nonce[4..12].copy_from_slice(&gen.to_le_bytes());

            let mut disk = vec![0u8; ENCRYPTED_PAGE_DISK_SIZE];
            disk[0..12].copy_from_slice(&nonce);
            disk[12..12 + PAGE_SIZE].copy_from_slice(&page.data);
            let tag = chacha20_poly1305_encrypt_in_place(
                key,
                &nonce,
                &nonce,
                &mut disk[12..12 + PAGE_SIZE],
            );
            disk[12 + PAGE_SIZE..ENCRYPTED_PAGE_DISK_SIZE].copy_from_slice(&tag);
            write_all_at(&self.file, &disk, offset)?;
        } else {
            write_all_at(&self.file, &page.data, offset)?;
        }
        Ok(())
    }

    /// Allocates a new page ID (reusing the free list first, otherwise advancing page_count in memory).
    /// Zero disk I/O on fresh allocation; the page is initialized directly in the BufferPool and
    /// written on eviction or checkpoint.
    pub fn allocate_page(&self) -> Result<PageId> {
        let mut meta = self.meta.lock().unwrap();
        if meta.free_list_head != 0 {
            let reused_id = meta.free_list_head;
            let mut page = Page::new();
            self.read_page(reused_id, &mut page)?;
            meta.free_list_head = page.next_page_id();
            return Ok(reused_id);
        }

        let new_id = meta.page_count;
        meta.page_count = meta
            .page_count
            .checked_add(1)
            .ok_or_else(|| DovetailError::OutOfBounds("Max page count reached".into()))?;
        Ok(new_id)
    }

    /// Persists the current MetaHeader to Page 0.
    pub fn flush_meta(&self) -> Result<()> {
        let mut meta = self.meta.lock().unwrap();
        meta.nonce_counter = self.nonce_gen.load(Ordering::Acquire);
        let mut meta_page = Page::new();
        meta.encode_into(&mut meta_page, self.encryption_key.as_ref());
        write_all_at(&self.file, &meta_page.data, 0)?;
        Ok(())
    }

    /// Returns a page to the intrusive on-disk free list.
    pub fn free_page(&self, page_id: PageId) -> Result<()> {
        if page_id == 0 {
            return Err(DovetailError::InvalidArgument(
                "Cannot free meta page 0".into(),
            ));
        }
        let mut meta = self.meta.lock().unwrap();
        let mut page = Page::new();
        page.init(page_id, PageType::Free);
        page.set_next_page_id(meta.free_list_head);
        self.write_page(page_id, &mut page)?;

        meta.free_list_head = page_id;
        meta.nonce_counter = self.nonce_gen.load(Ordering::Acquire);
        let mut meta_page = Page::new();
        meta.encode_into(&mut meta_page, self.encryption_key.as_ref());
        write_all_at(&self.file, &meta_page.data, 0)?;
        Ok(())
    }

    pub fn sync(&self) -> Result<()> {
        self.file.sync_data()?;
        Ok(())
    }
}
