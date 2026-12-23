use std::collections::HashMap;
use std::sync::RwLock;

use dovetail_common::{DovetailError, Result};

pub type KeyId = u32;

struct DictInner {
    str_to_id: HashMap<String, KeyId>,
    id_to_str: Vec<String>,
}

/// Concurrent Key Interning Dictionary mapping JSON object key strings <-> compact `u32` KeyIds.
///
/// Storing 4-byte KeyIds instead of repeating key strings in every JSON document reduces storage
/// size by 40-70% and lets `DJB` objects perform O(log k) integer binary search with zero string compares.
pub struct JsonKeyDict {
    inner: RwLock<DictInner>,
}

impl Default for JsonKeyDict {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonKeyDict {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(DictInner {
                str_to_id: HashMap::with_capacity(256),
                id_to_str: Vec::with_capacity(256),
            }),
        }
    }

    /// Interns `key` and returns its stable `KeyId` (fast read-lock hit for known keys).
    pub fn intern(&self, key: &str) -> KeyId {
        {
            let r = self.inner.read().unwrap();
            if let Some(&id) = r.str_to_id.get(key) {
                return id;
            }
        }
        let mut w = self.inner.write().unwrap();
        if let Some(&id) = w.str_to_id.get(key) {
            return id;
        }
        let id = w.id_to_str.len() as KeyId;
        let owned = key.to_owned();
        w.id_to_str.push(owned.clone());
        w.str_to_id.insert(owned, id);
        id
    }

    /// `intern` for a key that follows `previous` in its object. Ids are given in order of appearance, so
    /// documents of one kind mostly have consecutive ones, which are found without hashing.
    pub fn intern_after(&self, previous: Option<KeyId>, key: &str) -> KeyId {
        if let Some(previous) = previous {
            let next = previous.wrapping_add(1);
            let r = self.inner.read().unwrap();
            if r.id_to_str.get(next as usize).is_some_and(|k| k == key) {
                return next;
            }
        }
        self.intern(key)
    }

    /// Looks up an existing `KeyId` without mutating the dictionary (returns `None` if never seen).
    #[inline]
    pub fn lookup(&self, key: &str) -> Option<KeyId> {
        let r = self.inner.read().unwrap();
        r.str_to_id.get(key).copied()
    }

    /// Resolves a `KeyId` back to its key string.
    pub fn resolve(&self, id: KeyId) -> Option<String> {
        let r = self.inner.read().unwrap();
        r.id_to_str.get(id as usize).cloned()
    }

    pub fn len(&self) -> usize {
        self.inner.read().unwrap().id_to_str.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns a snapshot of all interned JSON keys in exact `KeyId` (`0..len`) order.
    pub fn all_keys_in_order(&self) -> Vec<String> {
        self.inner.read().unwrap().id_to_str.clone()
    }

    /// Serializes the full dictionary for catalog persistence.
    pub fn encode(&self) -> Vec<u8> {
        let r = self.inner.read().unwrap();
        let mut out = Vec::with_capacity(4 + r.id_to_str.len() * 16);
        out.extend_from_slice(&(r.id_to_str.len() as u32).to_le_bytes());
        for s in &r.id_to_str {
            let b = s.as_bytes();
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(b);
        }
        out
    }

    /// Restores a persisted dictionary from bytes.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() < 4 {
            return Err(DovetailError::Corruption("Truncated JsonKeyDict".into()));
        }
        let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
        let mut pos = 4usize;
        let mut str_to_id = HashMap::with_capacity(count);
        let mut id_to_str = Vec::with_capacity(count);
        for id in 0..count {
            if pos + 4 > buf.len() {
                return Err(DovetailError::Corruption(
                    "Truncated JsonKeyDict entry len".into(),
                ));
            }
            let len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            if pos + len > buf.len() {
                return Err(DovetailError::Corruption(
                    "Truncated JsonKeyDict entry bytes".into(),
                ));
            }
            let s = std::str::from_utf8(&buf[pos..pos + len])
                .map_err(|_| DovetailError::Corruption("Invalid UTF-8 in JsonKeyDict".into()))?
                .to_owned();
            pos += len;
            str_to_id.insert(s.clone(), id as KeyId);
            id_to_str.push(s);
        }
        Ok(Self {
            inner: RwLock::new(DictInner {
                str_to_id,
                id_to_str,
            }),
        })
    }
}
