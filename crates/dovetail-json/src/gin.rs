use dovetail_common::crc32c_append;

use crate::dict::KeyId;
use crate::djb::{DjbRef, DjbTag};

/// Compact binary GIN index token emitted for a `DJB` document (inspired by PostgreSQL `jsonb_path_ops`
/// + `jsonb_ops` hybrid).
///
/// Token wire layout (directly usable as B+Tree key prefix!):
/// - `0x01 | key_id (4B BE)`: top-level key existence token (accelerates `?`, `?|`, `?&`).
/// - `0x02 | path_hash (4B BE) | canonical_scalar_bytes`: path+leaf value token (accelerates `@>` containment!).
///   Array element positions are intentionally omitted from `path_hash` so `{"tags": ["a","b"]}`
///   matches `@> '{"tags": ["b"]}'` via direct B+Tree index lookup!
pub fn extract_gin_doc_tokens(doc: DjbRef<'_>) -> Vec<Vec<u8>> {
    let mut tokens = Vec::new();

    // 1. Top-level existence tokens for `?`, `?|`, `?&`
    match doc.tag() {
        DjbTag::Object => {
            for (kid, _) in doc.object_entries().unwrap() {
                let mut t = Vec::with_capacity(5);
                t.push(0x01);
                t.extend_from_slice(&kid.to_be_bytes());
                tokens.push(t);
            }
        }
        DjbTag::Array => {
            for elem in doc.array_iter().unwrap() {
                if let Some(s) = elem.as_str() {
                    let mut t = Vec::with_capacity(1 + s.len());
                    t.push(0x03);
                    t.extend_from_slice(s.as_bytes());
                    tokens.push(t);
                }
            }
        }
        _ => {}
    }

    // 2. Recursive path+value tokens for `@>` containment queries
    collect_path_value_tokens(doc, 0xA5A5_5A5A, &mut tokens);
    tokens.sort_unstable();
    tokens.dedup();
    tokens
}

/// Extracts the required GIN tokens for a `@>` containment probe document.
/// Any row containing `probe` MUST contain ALL tokens returned here!
/// A single value has none, as it is also contained in an array, where its token differs.
pub fn extract_gin_contains_query_tokens(probe: DjbRef<'_>) -> Vec<Vec<u8>> {
    if !matches!(probe.tag(), DjbTag::Array | DjbTag::Object) {
        return vec![];
    }
    let mut tokens = Vec::new();
    collect_path_value_tokens(probe, 0xA5A5_5A5A, &mut tokens);
    tokens.sort_unstable();
    tokens.dedup();
    tokens
}

/// Constructs the single GIN token for a top-level `?` key-exists query on an object.
#[inline]
pub fn gin_key_exists_token(key_id: KeyId) -> [u8; 5] {
    let mut t = [0u8; 5];
    t[0] = 0x01;
    t[1..5].copy_from_slice(&key_id.to_be_bytes());
    t
}

fn collect_path_value_tokens(node: DjbRef<'_>, path_hash: u32, out: &mut Vec<Vec<u8>>) {
    match node.tag() {
        DjbTag::Object => {
            for (kid, val) in node.object_entries().unwrap() {
                let next_hash = crc32c_append(path_hash, &kid.to_le_bytes());
                collect_path_value_tokens(val, next_hash, out);
            }
        }
        DjbTag::Array => {
            // Mix a fixed array marker once so array-wrapped paths stay unambiguous,
            // while keeping all elements at the same path_hash for containment matching!
            let arr_hash = crc32c_append(path_hash, &[0xFF]);
            for elem in node.array_iter().unwrap() {
                collect_path_value_tokens(elem, arr_hash, out);
            }
        }
        DjbTag::Null | DjbTag::False | DjbTag::True => {
            let mut t = Vec::with_capacity(6);
            t.push(0x02);
            t.extend_from_slice(&path_hash.to_be_bytes());
            t.push(node.tag() as u8);
            out.push(t);
        }
        DjbTag::Int64 | DjbTag::Float64 => {
            // Normalize integer & float to f64 bits so `1` and `1.0` produce identical GIN tokens!
            let f = node.as_f64().unwrap();
            let norm = if f == 0.0 { 0.0f64 } else { f };
            let mut t = Vec::with_capacity(14);
            t.push(0x02);
            t.extend_from_slice(&path_hash.to_be_bytes());
            t.push(0x10); // unified numeric tag
            t.extend_from_slice(&norm.to_bits().to_le_bytes());
            out.push(t);
        }
        DjbTag::String => {
            let s = node.as_str().unwrap().as_bytes();
            let mut t = Vec::with_capacity(6 + s.len().min(256));
            t.push(0x02);
            t.extend_from_slice(&path_hash.to_be_bytes());
            t.push(DjbTag::String as u8);
            if s.len() <= 256 {
                t.extend_from_slice(s);
            } else {
                // Hash long strings to keep GIN index keys compact
                let h = crc32c_append(0, s);
                t.extend_from_slice(&s[..64]);
                t.extend_from_slice(&h.to_le_bytes());
            }
            out.push(t);
        }
    }
}
