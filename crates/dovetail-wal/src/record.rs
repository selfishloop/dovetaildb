use dovetail_common::{
    chacha20_poly1305_decrypt_in_place, chacha20_poly1305_encrypt_in_place, crc32c, DovetailError,
    Lsn, Result, TableId, TxnId,
};

pub const WAL_RECORD_HEADER_SIZE: usize = 36;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WalOpType {
    BeginTxn = 1,
    CommitTxn = 2,
    AbortTxn = 3,
    PutRow = 4,
    DeleteRow = 5,
    Checkpoint = 6,
}

impl WalOpType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(WalOpType::BeginTxn),
            2 => Some(WalOpType::CommitTxn),
            3 => Some(WalOpType::AbortTxn),
            4 => Some(WalOpType::PutRow),
            5 => Some(WalOpType::DeleteRow),
            6 => Some(WalOpType::Checkpoint),
            _ => None,
        }
    }
}

/// Physiological WAL Record: logs only the compact logical/row delta (~60-150B)
/// instead of copying an entire 4KB/16KB page like SQLite's page-level WAL.
///
/// Wire format (little-endian):
/// - `0..4`:   crc32c (over bytes `4..total_len`)
/// - `4..8`:   total_len (u32, header + payload)
/// - `8..16`:  lsn (u64)
/// - `16..24`: txn_id (u64)
/// - `24..32`: prev_lsn (u64)
/// - `32`:     op_type (u8)
/// - `33..36`: reserved (3 bytes, 0)
/// - `36..`:   payload
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalRecord {
    pub lsn: Lsn,
    pub txn_id: TxnId,
    pub prev_lsn: Lsn,
    pub payload: WalPayload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorrowedWalPayload<'a> {
    PutRow {
        table_id: TableId,
        key: &'a [u8],
        value: &'a [u8],
    },
    DeleteRow {
        table_id: TableId,
        key: &'a [u8],
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalPayload {
    BeginTxn,
    CommitTxn,
    AbortTxn,
    PutRow {
        table_id: TableId,
        key: Vec<u8>,
        value: Vec<u8>,
    },
    DeleteRow {
        table_id: TableId,
        key: Vec<u8>,
    },
    Checkpoint {
        checkpoint_lsn: Lsn,
    },
}

impl WalPayload {
    #[inline]
    pub fn op_type(&self) -> WalOpType {
        match self {
            WalPayload::BeginTxn => WalOpType::BeginTxn,
            WalPayload::CommitTxn => WalOpType::CommitTxn,
            WalPayload::AbortTxn => WalOpType::AbortTxn,
            WalPayload::PutRow { .. } => WalOpType::PutRow,
            WalPayload::DeleteRow { .. } => WalOpType::DeleteRow,
            WalPayload::Checkpoint { .. } => WalOpType::Checkpoint,
        }
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        match self {
            WalPayload::BeginTxn | WalPayload::CommitTxn | WalPayload::AbortTxn => 0,
            WalPayload::PutRow { key, value, .. } => 4 + 2 + 4 + key.len() + value.len(),
            WalPayload::DeleteRow { key, .. } => 4 + 2 + key.len(),
            WalPayload::Checkpoint { .. } => 8,
        }
    }
}

impl WalRecord {
    /// Zero-allocation fast encoder for PutRow directly from borrowed slices.
    #[inline]
    pub fn encode_put_row_into(
        lsn: Lsn,
        txn_id: TxnId,
        prev_lsn: Lsn,
        table_id: TableId,
        key: &[u8],
        value: &[u8],
        out: &mut Vec<u8>,
    ) {
        let payload_len = 4 + 2 + 4 + key.len() + value.len();
        let total_len = WAL_RECORD_HEADER_SIZE + payload_len;
        let start = out.len();
        out.reserve(total_len);

        // Build the fixed 46-byte header on the stack (1 extend instead of 10 bounds checks)
        let mut hdr = [0u8; WAL_RECORD_HEADER_SIZE + 10];
        hdr[4..8].copy_from_slice(&(total_len as u32).to_le_bytes());
        hdr[8..16].copy_from_slice(&lsn.to_le_bytes());
        hdr[16..24].copy_from_slice(&txn_id.to_le_bytes());
        hdr[24..32].copy_from_slice(&prev_lsn.to_le_bytes());
        hdr[32] = WalOpType::PutRow as u8;
        hdr[36..40].copy_from_slice(&table_id.to_le_bytes());
        hdr[40..42].copy_from_slice(&(key.len() as u16).to_le_bytes());
        hdr[42..46].copy_from_slice(&(value.len() as u32).to_le_bytes());

        out.extend_from_slice(&hdr);
        out.extend_from_slice(key);
        out.extend_from_slice(value);

        let crc = crc32c(&out[start + 4..start + total_len]);
        out[start..start + 4].copy_from_slice(&crc.to_le_bytes());
    }

    /// Zero-allocation fast encoder for DeleteRow directly from borrowed slices.
    #[inline]
    pub fn encode_delete_row_into(
        lsn: Lsn,
        txn_id: TxnId,
        prev_lsn: Lsn,
        table_id: TableId,
        key: &[u8],
        out: &mut Vec<u8>,
    ) {
        let payload_len = 4 + 2 + key.len();
        let total_len = WAL_RECORD_HEADER_SIZE + payload_len;
        let start = out.len();
        out.reserve(total_len);

        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(total_len as u32).to_le_bytes());
        out.extend_from_slice(&lsn.to_le_bytes());
        out.extend_from_slice(&txn_id.to_le_bytes());
        out.extend_from_slice(&prev_lsn.to_le_bytes());
        out.push(WalOpType::DeleteRow as u8);
        out.extend_from_slice(&[0u8; 3]);

        out.extend_from_slice(&table_id.to_le_bytes());
        out.extend_from_slice(&(key.len() as u16).to_le_bytes());
        out.extend_from_slice(key);

        let crc = crc32c(&out[start + 4..start + total_len]);
        out[start..start + 4].copy_from_slice(&crc.to_le_bytes());
    }

    /// Zero-allocation fast encoder for CommitTxn.
    #[inline]
    pub fn encode_commit_into(lsn: Lsn, txn_id: TxnId, prev_lsn: Lsn, out: &mut Vec<u8>) {
        let total_len = WAL_RECORD_HEADER_SIZE;
        let start = out.len();
        out.reserve(total_len);
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(total_len as u32).to_le_bytes());
        out.extend_from_slice(&lsn.to_le_bytes());
        out.extend_from_slice(&txn_id.to_le_bytes());
        out.extend_from_slice(&prev_lsn.to_le_bytes());
        out.push(WalOpType::CommitTxn as u8);
        out.extend_from_slice(&[0u8; 3]);
        let crc = crc32c(&out[start + 4..start + total_len]);
        out[start..start + 4].copy_from_slice(&crc.to_le_bytes());
    }

    /// Serializes the WAL record directly into `out`, computing hardware-accelerated CRC32C.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        let payload_len = self.payload.encoded_len();
        let total_len = WAL_RECORD_HEADER_SIZE + payload_len;
        let start = out.len();
        out.reserve(total_len);

        // Placeholder for crc32c (filled after payload is written)
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(total_len as u32).to_le_bytes());
        out.extend_from_slice(&self.lsn.to_le_bytes());
        out.extend_from_slice(&self.txn_id.to_le_bytes());
        out.extend_from_slice(&self.prev_lsn.to_le_bytes());
        out.push(self.payload.op_type() as u8);
        out.extend_from_slice(&[0u8; 3]);

        match &self.payload {
            WalPayload::BeginTxn | WalPayload::CommitTxn | WalPayload::AbortTxn => {}
            WalPayload::PutRow {
                table_id,
                key,
                value,
            } => {
                out.extend_from_slice(&table_id.to_le_bytes());
                out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                out.extend_from_slice(&(value.len() as u32).to_le_bytes());
                out.extend_from_slice(key);
                out.extend_from_slice(value);
            }
            WalPayload::DeleteRow { table_id, key } => {
                out.extend_from_slice(&table_id.to_le_bytes());
                out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                out.extend_from_slice(key);
            }
            WalPayload::Checkpoint { checkpoint_lsn } => {
                out.extend_from_slice(&checkpoint_lsn.to_le_bytes());
            }
        }

        let crc = crc32c(&out[start + 4..start + total_len]);
        out[start..start + 4].copy_from_slice(&crc.to_le_bytes());
    }

    /// Encrypts a contiguous buffer of encoded plaintext WAL records with RFC 8439 ChaCha20-Poly1305,
    /// appending a 16-byte authentication tag to each record and updating its `total_len` and `crc32c`.
    pub fn encrypt_batch(plain_batch: &[u8], key: &[u8; 32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(plain_batch.len() + 256);
        let mut offset = 0usize;
        while offset + WAL_RECORD_HEADER_SIZE <= plain_batch.len() {
            let orig_len = u32::from_le_bytes(
                plain_batch[offset + 4..offset + 8].try_into().unwrap(),
            ) as usize;
            if orig_len < WAL_RECORD_HEADER_SIZE || offset + orig_len > plain_batch.len() {
                break;
            }
            let new_len = orig_len + 16;
            let lsn = u64::from_le_bytes(plain_batch[offset + 8..offset + 16].try_into().unwrap());
            let mut nonce = [0u8; 12];
            nonce[0..4].copy_from_slice(b"WAL1");
            nonce[4..12].copy_from_slice(&lsn.to_le_bytes());

            let start = out.len();
            out.reserve(new_len);
            out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
            out.extend_from_slice(&(new_len as u32).to_le_bytes());
            out.extend_from_slice(&lsn.to_le_bytes());
            let body_start = out.len();
            out.extend_from_slice(&plain_batch[offset + 16..offset + orig_len]);
            let mut aad = [0u8; 12];
            aad[0..4].copy_from_slice(&(new_len as u32).to_le_bytes());
            aad[4..12].copy_from_slice(&lsn.to_le_bytes());
            let tag = chacha20_poly1305_encrypt_in_place(key, &nonce, &aad, &mut out[body_start..]);
            out.extend_from_slice(&tag);
            let crc = crc32c(&out[start + 4..start + new_len]);
            out[start..start + 4].copy_from_slice(&crc.to_le_bytes());
            offset += orig_len;
        }
        out
    }

    /// Decodes a single WAL record from `buf` (plaintext).
    pub fn decode(buf: &[u8], min_expected_lsn: Lsn) -> Result<Option<(Self, usize)>> {
        Self::decode_with_key(buf, min_expected_lsn, None)
    }

    /// Decodes a single WAL record from `buf`, optionally verifying and decrypting with ChaCha20-Poly1305.
    /// Returns `Ok(Some((record, bytes_consumed)))`, `Ok(None)` at clean end-of-log / torn tail,
    /// or `Err` on structural error.
    pub fn decode_with_key(
        buf: &[u8],
        min_expected_lsn: Lsn,
        key: Option<&[u8; 32]>,
    ) -> Result<Option<(Self, usize)>> {
        if buf.len() < WAL_RECORD_HEADER_SIZE {
            return Ok(None);
        }

        let stored_crc = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let total_len = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as usize;

        // Zero sentinel or impossible length -> clean end of valid log.
        if total_len == 0 || total_len < WAL_RECORD_HEADER_SIZE || total_len > buf.len() {
            return Ok(None);
        }

        let computed_crc = crc32c(&buf[4..total_len]);
        if stored_crc != computed_crc {
            // Torn write or stale bytes from a previous recycled WAL cycle -> stop cleanly!
            return Ok(None);
        }

        let lsn = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        if lsn < min_expected_lsn {
            // Stale record from an older WAL cycle before truncation/reset -> stop cleanly!
            return Ok(None);
        }

        let decrypted_body: Vec<u8>;
        let body: &[u8] = if let Some(k) = key {
            if total_len < WAL_RECORD_HEADER_SIZE + 16 {
                return Ok(None);
            }
            let mut nonce = [0u8; 12];
            nonce[0..4].copy_from_slice(b"WAL1");
            nonce[4..12].copy_from_slice(&lsn.to_le_bytes());
            let aad = &buf[4..16];
            let tag: [u8; 16] = buf[total_len - 16..total_len].try_into().unwrap();
            let mut tmp = buf[16..total_len - 16].to_vec();
            if chacha20_poly1305_decrypt_in_place(k, &nonce, aad, &mut tmp, &tag).is_err() {
                return Ok(None);
            }
            decrypted_body = tmp;
            &decrypted_body
        } else {
            &buf[16..total_len]
        };

        if body.len() < WAL_RECORD_HEADER_SIZE - 16 {
            return Ok(None);
        }
        let txn_id = u64::from_le_bytes(body[0..8].try_into().unwrap());
        let prev_lsn = u64::from_le_bytes(body[8..16].try_into().unwrap());
        let op_type = WalOpType::from_u8(body[16]).ok_or_else(|| {
            DovetailError::WalError(format!("Unknown WAL op_type {}", body[16]))
        })?;

        let p = &body[WAL_RECORD_HEADER_SIZE - 16..];
        let payload = match op_type {
            WalOpType::BeginTxn => WalPayload::BeginTxn,
            WalOpType::CommitTxn => WalPayload::CommitTxn,
            WalOpType::AbortTxn => WalPayload::AbortTxn,
            WalOpType::PutRow => {
                if p.len() < 10 {
                    return Err(DovetailError::WalError("Truncated PutRow payload".into()));
                }
                let table_id = u32::from_le_bytes(p[0..4].try_into().unwrap());
                let key_len = u16::from_le_bytes(p[4..6].try_into().unwrap()) as usize;
                let val_len = u32::from_le_bytes(p[6..10].try_into().unwrap()) as usize;
                if p.len() < 10 + key_len + val_len {
                    return Err(DovetailError::WalError("PutRow length overflow".into()));
                }
                let key = p[10..10 + key_len].to_vec();
                let value = p[10 + key_len..10 + key_len + val_len].to_vec();
                WalPayload::PutRow {
                    table_id,
                    key,
                    value,
                }
            }
            WalOpType::DeleteRow => {
                if p.len() < 6 {
                    return Err(DovetailError::WalError("Truncated DeleteRow payload".into()));
                }
                let table_id = u32::from_le_bytes(p[0..4].try_into().unwrap());
                let key_len = u16::from_le_bytes(p[4..6].try_into().unwrap()) as usize;
                if p.len() < 6 + key_len {
                    return Err(DovetailError::WalError("DeleteRow length overflow".into()));
                }
                let key = p[6..6 + key_len].to_vec();
                WalPayload::DeleteRow { table_id, key }
            }
            WalOpType::Checkpoint => {
                if p.len() < 8 {
                    return Err(DovetailError::WalError("Truncated Checkpoint payload".into()));
                }
                let checkpoint_lsn = u64::from_le_bytes(p[0..8].try_into().unwrap());
                WalPayload::Checkpoint { checkpoint_lsn }
            }
        };

        Ok(Some((
            Self {
                lsn,
                txn_id,
                prev_lsn,
                payload,
            },
            total_len,
        )))
    }

    /// Zero-allocation plaintext header + CRC32C validator for Pass 1 recovery & tail scans.
    /// Returns `Ok(Some((lsn, txn_id, op_type, total_len)))` on valid record, `Ok(None)` at torn/stale tail.
    #[inline]
    pub fn verify_header_plaintext(
        buf: &[u8],
        min_expected_lsn: Lsn,
    ) -> Result<Option<(Lsn, TxnId, WalOpType, usize)>> {
        if buf.len() < WAL_RECORD_HEADER_SIZE {
            return Ok(None);
        }
        let stored_crc = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let total_len = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as usize;
        if total_len == 0 || total_len < WAL_RECORD_HEADER_SIZE || total_len > buf.len() {
            return Ok(None);
        }
        if stored_crc != crc32c(&buf[4..total_len]) {
            return Ok(None);
        }
        let lsn = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        if lsn < min_expected_lsn {
            return Ok(None);
        }
        let txn_id = u64::from_le_bytes(buf[16..24].try_into().unwrap());
        let op_type = WalOpType::from_u8(buf[32]).ok_or_else(|| {
            DovetailError::WalError(format!("Unknown WAL op_type {}", buf[32]))
        })?;
        let p = &buf[WAL_RECORD_HEADER_SIZE..total_len];
        match op_type {
            WalOpType::PutRow => {
                if p.len() < 10 {
                    return Err(DovetailError::WalError("Truncated PutRow payload".into()));
                }
                let key_len = u16::from_le_bytes(p[4..6].try_into().unwrap()) as usize;
                let val_len = u32::from_le_bytes(p[6..10].try_into().unwrap()) as usize;
                if p.len() < 10 + key_len + val_len {
                    return Err(DovetailError::WalError("PutRow length overflow".into()));
                }
            }
            WalOpType::DeleteRow => {
                if p.len() < 6 {
                    return Err(DovetailError::WalError("Truncated DeleteRow payload".into()));
                }
                let key_len = u16::from_le_bytes(p[4..6].try_into().unwrap()) as usize;
                if p.len() < 6 + key_len {
                    return Err(DovetailError::WalError("DeleteRow length overflow".into()));
                }
            }
            WalOpType::Checkpoint => {
                if p.len() < 8 {
                    return Err(DovetailError::WalError("Truncated Checkpoint payload".into()));
                }
            }
            WalOpType::BeginTxn | WalOpType::CommitTxn | WalOpType::AbortTxn => {}
        }
        Ok(Some((lsn, txn_id, op_type, total_len)))
    }

    /// Zero-allocation borrowed redo decoder for Pass 2 plaintext records whose CRC32C and payload
    /// bounds were ALREADY verified in Pass 1 (`verify_header_plaintext`).
    #[inline]
    pub fn decode_borrowed_redo_unchecked(
        buf: &[u8],
    ) -> Option<(Lsn, TxnId, BorrowedWalPayload<'_>)> {
        if buf.len() < WAL_RECORD_HEADER_SIZE {
            return None;
        }
        let lsn = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let txn_id = u64::from_le_bytes(buf[16..24].try_into().unwrap());
        let p = &buf[WAL_RECORD_HEADER_SIZE..];
        match buf[32] {
            4 => {
                // PutRow
                let table_id = u32::from_le_bytes(p[0..4].try_into().unwrap());
                let key_len = u16::from_le_bytes(p[4..6].try_into().unwrap()) as usize;
                let val_len = u32::from_le_bytes(p[6..10].try_into().unwrap()) as usize;
                let key = &p[10..10 + key_len];
                let value = &p[10 + key_len..10 + key_len + val_len];
                Some((
                    lsn,
                    txn_id,
                    BorrowedWalPayload::PutRow {
                        table_id,
                        key,
                        value,
                    },
                ))
            }
            5 => {
                // DeleteRow
                let table_id = u32::from_le_bytes(p[0..4].try_into().unwrap());
                let key_len = u16::from_le_bytes(p[4..6].try_into().unwrap()) as usize;
                let key = &p[6..6 + key_len];
                Some((lsn, txn_id, BorrowedWalPayload::DeleteRow { table_id, key }))
            }
            _ => None,
        }
    }
}
