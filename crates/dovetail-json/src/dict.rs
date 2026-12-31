use std::collections::HashMap;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{RwLock, RwLockReadGuard};

use dovetail_common::{hash::FastState, DovetailError, Result};

pub type KeyId = u32;

struct DictInner {
    str_to_id: HashMap<String, KeyId, FastState>,
    id_to_str: Vec<String>,
}

/// Concurrent Key Interning Dictionary mapping JSON object key strings <-> compact `u32` KeyIds.
///
/// Storing 4-byte KeyIds instead of repeating key strings in every JSON document reduces storage
/// size by 40-70% and lets `DJB` objects perform O(log k) integer binary search with zero string compares.
pub struct JsonKeyDict {
    inner: RwLock<DictInner>,
    /// No other dictionary of this process has the same number.
    number: u64,
}

static DICTIONARIES: AtomicU64 = AtomicU64::new(0);

fn next_number() -> u64 {
    DICTIONARIES.fetch_add(1, Ordering::Relaxed)
}

const KNOWN: usize = 32;

/// A key that a thread has looked up, and the number of the dictionary. The id of a key never changes.
type Known = Option<(u64, String, KeyId)>;

thread_local! {
    // The threads of a scan would wait for each other at the lock.
    static LOOKED_UP: RefCell<[Known; KNOWN]> = const { RefCell::new([const { None }; KNOWN]) };
}

/// Interns the keys of one document. The dictionary stays locked for reading meanwhile, so nothing else may
/// use it on this thread.
pub(crate) struct Interner<'a> {
    dict: &'a JsonKeyDict,
    inner: Option<RwLockReadGuard<'a, DictInner>>,
}

impl<'a> Interner<'a> {
    pub fn new(dict: &'a JsonKeyDict) -> Interner<'a> {
        Interner { dict, inner: None }
    }

    /// `guesses` are ids that the key may have. A right one is found without hashing.
    pub fn intern(&mut self, guesses: [Option<KeyId>; 2], key: &str) -> KeyId {
        let dict = self.dict;
        let inner = self.inner.get_or_insert_with(|| dict.inner.read().unwrap());
        let is_it = |id: &KeyId| inner.id_to_str.get(*id as usize).is_some_and(|k| k == key);
        if let Some(id) = guesses.into_iter().flatten().find(is_it).or_else(|| inner.str_to_id.get(key).copied()) {
            return id;
        }
        self.inner = None;
        dict.intern(key)
    }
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
                str_to_id: HashMap::with_capacity_and_hasher(256, FastState::default()),
                id_to_str: Vec::with_capacity(256),
            }),
            number: next_number(),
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

    /// Looks up an existing `KeyId` without mutating the dictionary (returns `None` if never seen).
    pub fn lookup(&self, key: &str) -> Option<KeyId> {
        let bytes = key.as_bytes();
        let (Some(first), Some(last)) = (bytes.first(), bytes.last()) else { return self.search(key) };
        let place = (*first as usize * 7 + *last as usize * 3 + bytes.len()) % KNOWN;
        LOOKED_UP.with_borrow_mut(|known| {
            if let Some((number, name, id)) = &known[place] {
                if *number == self.number && name == key {
                    return Some(*id);
                }
            }
            let id = self.search(key)?;
            if key.len() <= 64 {
                known[place] = Some((self.number, key.to_owned(), id));
            }
            Some(id)
        })
    }

    fn search(&self, key: &str) -> Option<KeyId> {
        self.inner.read().unwrap().str_to_id.get(key).copied()
    }

    /// Calls `f` with all keys, the one with id 0 first.
    pub fn with_keys<T>(&self, f: impl FnOnce(&[String]) -> T) -> T {
        f(&self.inner.read().unwrap().id_to_str)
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
        let mut str_to_id = HashMap::with_capacity_and_hasher(count, FastState::default());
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
            number: next_number(),
        })
    }
}
