pub mod dict;
pub mod djb;
pub mod gin;
pub mod ops;

pub use dict::{JsonKeyDict, KeyId};
pub use djb::{
    build_array, build_bool, build_null, build_number, build_object, build_string, compile_json_path,
    compile_path_segments, json_text_kind, parse_json_to_djb, push_json_string, CompiledPathStep, DjbRef, DjbTag,
};
pub use gin::{extract_gin_contains_query_tokens, extract_gin_doc_tokens, gin_key_exists_token};
pub use ops::{
    djb_equals, get_path, jsonb_insert, jsonb_set, jsonb_strip_nulls, op_concat, op_contains, op_delete_index,
    op_delete_keys, op_delete_path, op_key_exists, NULL_STEP,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn text(json: &str, dict: &JsonKeyDict) -> Result<String, String> {
        match parse_json_to_djb(json, dict) {
            Ok(djb) => Ok(DjbRef::new(&djb).unwrap().to_json_string(dict)),
            Err(dovetail_common::DovetailError::Sql { code, .. }) => Err(code.into()),
            Err(other) => panic!("{other}"),
        }
    }

    /// The answers are PostgreSQL's.
    #[test]
    fn reads_and_writes_json_like_postgresql() {
        let dict = JsonKeyDict::new();
        for (json, expected) in [
            (r#" {"bb":1,"a":[1,2,{}],"a":[]} "#, Ok(r#"{"a": [], "bb": 1}"#)),
            (r#"{"b":{"x":1,"x":{"y":2,"y":3}},"a":1}"#, Ok(r#"{"a": 1, "b": {"x": {"y": 3}}}"#)),
            ("1.10", Ok("1.10")),
            ("-0", Ok("0")),
            ("-0.0", Ok("0.0")),
            ("1e5", Ok("100000")),
            ("1.5E-3", Ok("0.0015")),
            ("0.1", Ok("0.1")),
            ("12345678901234567890", Ok("12345678901234567890")),
            ("9223372036854775808", Ok("9223372036854775808")),
            ("1e400000", Err("22003")),
            (r#""x\"y\\z\u015f\n\ud83d\ude00/\/""#, Ok(r#""x\"y\\zş\n😀//""#)),
            ("\"ş\u{1f600}\"", Ok("\"ş\u{1f600}\"")),
            (r#""\ud83d""#, Err("22P02")),
            (r#""\ud83d\u0041""#, Err("22P02")),
            (r#""\u0000""#, Err("22P05")),
            ("01", Err("22P02")),
            ("1.", Err("22P02")),
            (".5", Err("22P02")),
            ("1x", Err("22P02")),
            ("\"a\nb\"", Err("22P02")),
            ("", Err("22P02")),
            ("nul", Err("22P02")),
            ("[1,]", Err("22P02")),
            ("[1", Err("22P02")),
            (r#"{"a"}"#, Err("22P02")),
            (r#"{"a":1,}"#, Err("22P02")),
            ("[1] 2", Err("22P02")),
        ] {
            assert_eq!(text(json, &dict), expected.map(str::to_owned).map_err(str::to_owned), "{json}");
        }
        assert_eq!(text(&"[".repeat(100_000), &dict), Err("54001".into()));
    }

    /// Values of all sizes, as the headers have a short and a long form.
    #[test]
    fn values_of_all_sizes_survive() {
        let list = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
        let object = |n: usize, value: &str| {
            let fields: Vec<_> = (0..n).map(|i| format!(r#""k{i:05}": {value}"#)).collect();
            format!("{{{}}}", fields.join(", "))
        };
        let mut docs = vec![];
        for n in [0, 1, 5, 255, 256, 300] {
            docs.push(format!("[{}]", list(n)));
            docs.push(object(n, &format!("[{}]", list(n))));
            docs.push(format!(r#"{{"k00000": [{}, [{}]], "k00001": {}}}"#, object(n, "[true]"), list(n), object(3, "{}")));
        }
        for n in 65_520..65_540 {
            docs.push(format!(r#"["{}"]"#, "y".repeat(n)));
            docs.push(format!(r#"{{"k00000": "{}"}}"#, "y".repeat(n)));
        }
        for other_keys in [0, 65_400] {
            let dict = JsonKeyDict::new();
            for i in 0..other_keys {
                dict.intern(&format!("other{i}"));
            }
            for doc in &docs {
                assert_eq!(text(doc, &dict).as_ref(), Ok(doc));
            }
        }
    }

    #[test]
    fn keys_in_any_order_get_their_own_ids() {
        let dict = JsonKeyDict::new();
        let read = |doc: &str| DjbRef::new(&parse_json_to_djb(doc, &dict).unwrap()).unwrap().to_json_string(&dict);
        // Again and again, so that the ids are known from the second time on.
        for _ in 0..3 {
            for doc in [
                r#"{"a": 1, "b": {"c": [{"d": 1, "e": 2}, {"d": 3, "e": 4}]}, "f": 5}"#,
                r#"[{"d": 1}, {"e": 2}, {"a": {"d": 3}}, {"b": 4}]"#,
                r#"{"": {"": 1}}"#,
            ] {
                assert_eq!(read(doc), doc);
            }
            assert_eq!(read(r#"{"e": 1, "a": 2, "e": 3, "\u0061": 4}"#), r#"{"a": 4, "e": 3}"#);
        }
        for bad in [r#"{"a": "x"#, "[\"a\u{1}b\"]", r#"{"new1": 1, "new2" 2}"#, r#"["\"#] {
            assert!(parse_json_to_djb(bad, &dict).is_err(), "{bad}");
        }
    }

    #[test]
    fn operators_agree_with_postgresql() {
        let dict = JsonKeyDict::new();
        let json = |s: &str| parse_json_to_djb(s, &dict).unwrap();
        let read = |b: &[u8]| DjbRef::new(b).unwrap().to_json_string(&dict);
        let contains = |a: &str, b: &str| op_contains(DjbRef::new(&json(a)).unwrap(), DjbRef::new(&json(b)).unwrap());
        for (a, b, expected) in [
            (r#"{"a":{"b":1,"c":2}}"#, r#"{"a":{"b":1.0}}"#, true),
            ("[1,2,3]", "[3,1,1]", true),
            (r#"["foo","bar"]"#, r#""bar""#, true),
            ("[[1,2]]", "[1]", false),
            ("[[1,2]]", "1", false),
            ("[[1,2]]", "[[1]]", true),
            ("1", "[1]", false),
            (r#"{"a":[1]}"#, r#"{"a":1}"#, false),
        ] {
            assert_eq!(contains(a, b), expected, "{a} @> {b}");
        }

        let doc = json(r#"{"a":{"b":[1,2]},"n":null}"#);
        let doc = DjbRef::new(&doc).unwrap();
        let new = json("9");
        let new = DjbRef::new(&new).unwrap();
        let edited = [
            jsonb_set(doc, &["a", "b", "-1"], new, true, &dict).unwrap(),
            jsonb_set(doc, &["a", "b", "7"], new, true, &dict).unwrap(),
            jsonb_set(doc, &["x"], new, false, &dict).unwrap(),
            jsonb_set(doc, &["x", "y"], new, true, &dict).unwrap(),
            jsonb_insert(doc, &["a", "b", "0"], new, true, &dict).unwrap(),
            op_delete_path(doc, &["a", "b", "0"], &dict).unwrap(),
            op_delete_keys(doc, &["a", "zz"], &dict).unwrap(),
            jsonb_strip_nulls(doc, false),
        ];
        let expected = [
            r#"{"a": {"b": [1, 9]}, "n": null}"#,
            r#"{"a": {"b": [1, 2, 9]}, "n": null}"#,
            r#"{"a": {"b": [1, 2]}, "n": null}"#,
            r#"{"a": {"b": [1, 2]}, "n": null}"#,
            r#"{"a": {"b": [1, 9, 2]}, "n": null}"#,
            r#"{"a": {"b": [2]}, "n": null}"#,
            r#"{"n": null}"#,
            r#"{"a": {"b": [1, 2]}}"#,
        ];
        assert_eq!(edited.map(|e| read(&e)), expected);
        assert!(jsonb_set(doc, &["a", "b", "x"], new, true, &dict).is_err());
        assert!(jsonb_insert(doc, &["a"], new, false, &dict).is_err());
        assert!(op_delete_index(doc, 0).is_err());
        assert_eq!(get_path(doc, &["a", "b", "-1"], &dict).unwrap().as_i64(), Some(2));
        let path = compile_json_path("$.a.b", &dict).unwrap();
        assert_eq!(doc.extract_compiled_path(&path).unwrap().array_len(), Some(2));
    }

    /// A row must have all tokens of a document that it contains, else an index misses it.
    #[test]
    fn index_tokens_of_a_part_are_among_those_of_the_whole() {
        let dict = JsonKeyDict::new();
        let json = |s: &str| parse_json_to_djb(s, &dict).unwrap();
        for (doc, part) in [
            (r#"{"u":{"id":1.0,"c":"x"},"tags":["a","b"]}"#, r#"{"tags":["b"],"u":{"id":1}}"#),
            (r#"["foo","bar"]"#, r#""bar""#),
            ("[[1,2],3]", "[[2]]"),
        ] {
            let (doc, part) = (json(doc), json(part));
            let (doc, part) = (DjbRef::new(&doc).unwrap(), DjbRef::new(&part).unwrap());
            assert!(op_contains(doc, part));
            let tokens = extract_gin_doc_tokens(doc);
            assert!(extract_gin_contains_query_tokens(part).iter().all(|t| tokens.contains(t)));
        }
    }

    #[test]
    fn dictionary_survives_saving() {
        let dict = JsonKeyDict::new();
        dict.intern("a");
        dict.intern("city");
        let loaded = JsonKeyDict::decode(&dict.encode()).unwrap();
        assert_eq!(loaded.lookup("city"), dict.lookup("city"));
        assert_eq!(loaded.resolve(dict.lookup("city").unwrap()).as_deref(), Some("city"));
    }

    /// Checking a text says the same about it as reading it.
    #[test]
    fn checked_like_read() {
        let dict = JsonKeyDict::new();
        let deep = |n| format!("{}1{}", "[".repeat(n), "]".repeat(n));
        let digits = |n| "9".repeat(n);
        let texts = [
            "", " ", "1", " -0 ", "01", "-", "1.", ".5", "1.5e3", "1e", "1e-20000", "1e20000", "1a", "true", "tru", "truex", "null",
            "\"a\"", "\"a", "\"\\u00e9\"", "\"\\u0000\"", "\"\\ud800\"", "\"\\ud83d\\ude00\"", "\"\\x\"", "\"\t\"", "[]", "[ ]", "[1,]",
            "[1 2]", "[1, [2, {}]]", "{}", "{ }", "{\"a\":1}", "{\"a\" 1}", "{\"a\":1,}", "{a:1}", "{\"a\":1,\"a\":[1,{\"b\":null}]}",
            "{\"a\":{\"b\":{\"c\":\"d\"}}} ", "{\"a\":1} x", "[1", "]", "1 1", "123456789012345678", "1234567890123456789012", "0.1234567890123456789",
        ];
        let long = [deep(100), deep(501), digits(16383), digits(16384), format!("0.{}", digits(16383)), format!("0.{}", digits(16384))];
        for text in texts.into_iter().chain(long.iter().map(String::as_str)) {
            let read = parse_json_to_djb(text, &dict).map(|v| DjbRef::new(&v).unwrap().type_name()).map_err(|e| e.to_string());
            assert_eq!(json_text_kind(text).map_err(|e| e.to_string()), read, "{}", &text[..text.len().min(60)]);
        }
    }
}
