pub mod dict;
pub mod djb;
pub mod gin;
pub mod ops;
pub mod value;

pub use dict::{JsonKeyDict, KeyId};
pub use djb::{
    compile_json_path, compile_path_segments, encode_djb, encode_djb_into, parse_json_to_djb,
    CompiledPathStep, DjbRef, DjbTag,
};
pub use gin::{
    extract_gin_contains_query_tokens, extract_gin_doc_tokens, gin_key_exists_token,
};
pub use ops::{
    djb_equals, jsonb_array_elements, jsonb_array_elements_text, jsonb_array_length, jsonb_each,
    jsonb_each_text, jsonb_insert, jsonb_object_keys, jsonb_path_query, jsonb_pretty, jsonb_set,
    jsonb_strip_nulls, jsonb_typeof, op_all_keys_exist, op_any_key_exists, op_arrow_idx,
    op_arrow_key, op_arrow_text_idx, op_arrow_text_key, op_concat, op_contained_by, op_contains,
    op_delete_index, op_delete_key, op_delete_keys, op_delete_path, op_hash_arrow,
    op_hash_arrow_text, op_key_exists, op_path_exists, op_path_match,
};
pub use value::JsonValue;

#[cfg(test)]
mod tests {
    use super::*;

    /// Parsing directly must give the same bytes as encoding the parsed value, for all header sizes.
    #[test]
    fn direct_parser_agrees_with_encoder() {
        let long = "x".repeat(40_000);
        let list = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        // Sorted, as the encoder writes the values in key order.
        let object = |n: usize, value: &str| {
            let fields: Vec<_> = (0..n).map(|i| format!(r#""k{i:05}":{value}"#)).collect();
            format!("{{{}}}", fields.join(","))
        };
        let mut docs = vec!["[]".into(), "{}".into(), "[[],{},[{}]]".into(), " [ 1 , -2.5e3 , \"a\" , null ] ".into()];
        for n in [1, 5, 255, 256, 300] {
            docs.push(format!("[{}]", list(n)));
            docs.push(object(n, "7"));
            docs.push(object(n, &format!("[{}]", list(n))));
            docs.push(format!(r#"{{"k00000":[{},{}],"k00001":{}}}"#, object(n, "[true]"), list(n), object(3, "{}")));
        }
        docs.push(format!(r#"{{"k00000":"{long}","k00001":{{"k00000":"{long}"}},"k00002":[1,"{long}"]}}"#));
        // Around the largest size of the short headers.
        for n in 65_520..65_540 {
            docs.push(format!(r#"["{}"]"#, "y".repeat(n)));
            docs.push(format!(r#"{{"k00000":"{}"}}"#, "y".repeat(n)));
        }
        for first_key in [0, 65_400] {
            let dict = JsonKeyDict::new();
            for i in 0..first_key {
                dict.intern(&format!("other{i}"));
            }
            for i in 0..300 {
                dict.intern(&format!("k{i:05}"));
            }
            for doc in &docs {
                let direct = parse_json_to_djb(doc, &dict).unwrap();
                let value = JsonValue::parse(doc).unwrap();
                let encoded = encode_djb(&value, &dict);
                assert!(direct == encoded, "{:.100}", doc);
                let djb = DjbRef::new(&direct).unwrap();
                assert!(djb.encoded_len() == direct.len(), "{:.100}", doc);
                assert!(djb.to_owned_value(&dict) == value, "{:.100}", doc);
            }
        }
    }

    #[test]
    fn repeated_and_unordered_keys() {
        let dict = JsonKeyDict::new();
        for doc in [
            r#"{"a":1,"b":{"c":2,"a":3},"d":4}"#,
            r#"{"d":4,"b":{"a":3,"c":2},"a":1}"#,
            r#"{"d":0,"b":[9,{"a":1}],"b":{"c":0,"a":3,"c":2},"a":1,"d":4}"#,
        ] {
            let djb = parse_json_to_djb(doc, &dict).unwrap();
            let value = DjbRef::new(&djb).unwrap().to_owned_value(&dict);
            assert_eq!(value, JsonValue::parse(r#"{"a":1,"b":{"a":3,"c":2},"d":4}"#).unwrap());
        }
        assert_eq!(dict.len(), 4);
        for broken in [r#"{"a":1"#, r#"[1,{"a":2]"#, r#"{"a"}"#, "[1,", "[1] 2"] {
            assert!(parse_json_to_djb(broken, &dict).is_err(), "{broken}");
        }
    }

    #[test]
    fn full_postgresql_jsonb_operator_parity_and_gin_tokens() {
        let dict = JsonKeyDict::new();
        let raw = r#"{
            "user": {"id": 42, "name": "Serkan", "address": {"city": "Istanbul", "zip": 34000}},
            "tags": ["rust", "database", "vip"],
            "items": [
                {"sku": "A1", "price": 120},
                {"sku": "B2", "price": 45},
                {"sku": "C3", "price": 300}
            ],
            "note": null
        }"#;

        let djb_bytes = parse_json_to_djb(raw, &dict).unwrap();
        let doc = DjbRef::new(&djb_bytes).unwrap();

        // 1. Access operators: ->, ->>, #>, #>>
        assert_eq!(
            op_hash_arrow_text(doc, &["user", "address", "city"], &dict).as_deref(),
            Some("Istanbul")
        );
        assert_eq!(
            op_hash_arrow(doc, &["items", "-1", "price"], &dict)
                .unwrap()
                .as_i64(),
            Some(300)
        );
        assert_eq!(
            op_arrow_text_idx(op_arrow_key(doc, "tags", &dict).unwrap(), 0, &dict).as_deref(),
            Some("rust")
        );

        // Pre-compiled path zero-copy lookup
        let compiled = compile_json_path("$.user.address.city", &dict).unwrap();
        assert_eq!(
            doc.extract_compiled_path(&compiled).unwrap().as_str(),
            Some("Istanbul")
        );

        // 2. Containment & existence: @>, <@, ?, ?|, ?&
        let probe1 = parse_json_to_djb(r#"{"user":{"address":{"city":"Istanbul"}},"tags":["vip"]}"#, &dict).unwrap();
        let probe2 = parse_json_to_djb(r#"{"user":{"address":{"city":"Ankara"}}}"#, &dict).unwrap();
        assert!(op_contains(doc, DjbRef::new(&probe1).unwrap()));
        assert!(op_contained_by(DjbRef::new(&probe1).unwrap(), doc));
        assert!(!op_contains(doc, DjbRef::new(&probe2).unwrap()));

        assert!(op_key_exists(doc, "user", &dict));
        assert!(!op_key_exists(doc, "missing", &dict));
        assert!(op_any_key_exists(doc, &["missing", "tags"], &dict));
        assert!(op_all_keys_exist(doc, &["user", "tags", "items"], &dict));
        assert!(!op_all_keys_exist(doc, &["user", "missing"], &dict));

        // 3. Concatenation & deletion: ||, -, #-
        let extra = parse_json_to_djb(r#"{"tier":"gold"}"#, &dict).unwrap();
        let merged = op_concat(doc, DjbRef::new(&extra).unwrap(), &dict);
        let merged_ref = DjbRef::new(&merged).unwrap();
        assert_eq!(
            op_arrow_text_key(merged_ref, "tier", &dict).as_deref(),
            Some("gold")
        );

        let del_key = op_delete_key(merged_ref, "tier", &dict);
        assert!(!op_key_exists(DjbRef::new(&del_key).unwrap(), "tier", &dict));

        let del_path = op_delete_path(doc, &["user", "address", "zip"], &dict);
        assert!(op_hash_arrow(DjbRef::new(&del_path).unwrap(), &["user", "address", "zip"], &dict).is_none());

        // 4. Functions: jsonb_set, jsonb_insert, jsonb_strip_nulls, jsonb_each, jsonb_path_query
        let new_city = parse_json_to_djb(r#""Izmir""#, &dict).unwrap();
        let updated = jsonb_set(doc, &["user", "address", "city"], DjbRef::new(&new_city).unwrap(), true, &dict);
        assert_eq!(
            op_hash_arrow_text(DjbRef::new(&updated).unwrap(), &["user", "address", "city"], &dict).as_deref(),
            Some("Izmir")
        );

        let stripped = jsonb_strip_nulls(doc, &dict);
        assert!(!op_key_exists(DjbRef::new(&stripped).unwrap(), "note", &dict));

        // SQL/JSON Path: wildcard + filter predicate + recursive descent!
        let expensive = jsonb_path_query(doc, "$.items[*] ? (@.price > 100).sku", &dict).unwrap();
        let skus: Vec<&str> = expensive.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(skus, vec!["A1", "C3"]);
        assert!(op_path_exists(doc, "$..city", &dict).unwrap());
        assert!(op_path_match(doc, "$.items[*] ? (@.price >= 300)", &dict).unwrap());

        // 5. GIN Token containment subset property: every query token MUST appear in doc tokens!
        let doc_tokens = extract_gin_doc_tokens(doc);
        let q_tokens = extract_gin_contains_query_tokens(DjbRef::new(&probe1).unwrap());
        assert!(!q_tokens.is_empty());
        for qt in &q_tokens {
            assert!(
                doc_tokens.contains(qt),
                "GIN doc tokens must contain every probe token"
            );
        }

        // 6. Dictionary encode/decode persistence roundtrip
        let dict_bytes = dict.encode();
        let dict2 = JsonKeyDict::decode(&dict_bytes).unwrap();
        assert_eq!(dict2.lookup("city"), dict.lookup("city"));
        assert_eq!(dict2.resolve(dict.lookup("city").unwrap()).as_deref(), Some("city"));
    }
}
