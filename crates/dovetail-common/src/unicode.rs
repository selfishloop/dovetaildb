//! Normal forms of Unicode and character sets of one byte.
//!
//! The tables are those of Unicode 16, like PostgreSQL 18's. `tools/unicode/generate.py` writes them.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::OnceLock;

use crate::{DovetailError, Result};

static DATA: &[u8] = include_bytes!("unicode.bin");

/// The version of the tables.
pub const VERSION: &str = "16.0";

struct Tables {
    assigned: Vec<[u32; 2]>,
    classes: Vec<[u32; 3]>,
    /// Character and start of its parts.
    parts: Vec<[u32; 2]>,
    text: Vec<char>,
    pairs: HashMap<(char, char), char>,
    charsets: &'static [u8],
}

const COMPATIBLE: u32 = 1 << 31;
const EXCLUDED: u32 = 1 << 30;

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut rest = DATA;
        fn number(rest: &mut &'static [u8]) -> u32 {
            let (first, tail) = rest.split_first_chunk().expect("unicode.bin");
            *rest = tail;
            u32::from_le_bytes(*first)
        }
        fn rows<const N: usize>(rest: &mut &'static [u8], count: u32) -> Vec<[u32; N]> {
            (0..count).map(|_| std::array::from_fn(|_| number(rest))).collect()
        }
        let count = number(&mut rest);
        let assigned = rows(&mut rest, count);
        let count = number(&mut rest);
        let classes = rows(&mut rest, count);
        let count = number(&mut rest);
        let parts: Vec<[u32; 2]> = rows(&mut rest, count + 1);
        let length = parts[count as usize][1];
        let text: Vec<char> = (0..length).map(|_| char::from_u32(number(&mut rest)).expect("unicode.bin")).collect();
        let mut pairs = HashMap::new();
        for pair in parts.windows(2) {
            let (start, end) = (pair[0][1], pair[1][1] & !(COMPATIBLE | EXCLUDED));
            if start & (COMPATIBLE | EXCLUDED) == 0 && end - start == 2 {
                let char = char::from_u32(pair[0][0]).expect("unicode.bin");
                pairs.insert((text[start as usize], text[start as usize + 1]), char);
            }
        }
        Tables { assigned, classes, parts, text, pairs, charsets: rest }
    })
}

fn in_range(c: char, first: u32, last: u32) -> Ordering {
    if (c as u32) < first {
        Ordering::Greater
    } else if c as u32 > last {
        Ordering::Less
    } else {
        Ordering::Equal
    }
}

pub fn is_assigned(c: char) -> bool {
    tables().assigned.binary_search_by(|r| in_range(c, r[0], r[1])).is_ok()
}

fn class(c: char) -> u32 {
    if c < '\u{300}' {
        return 0;
    }
    let classes = &tables().classes;
    classes.binary_search_by(|r| in_range(c, r[0], r[1])).map_or(0, |i| classes[i][2])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    Nfc,
    Nfd,
    Nfkc,
    Nfkd,
}

impl Form {
    pub fn named(name: &str) -> Option<Form> {
        Some(match name.to_ascii_uppercase().as_str() {
            "NFC" => Form::Nfc,
            "NFD" => Form::Nfd,
            "NFKC" => Form::Nfkc,
            "NFKD" => Form::Nfkd,
            _ => return None,
        })
    }
}

// Syllables of Hangul are made of their letters by calculation.
const SYLLABLES: u32 = 0xAC00;
const LEADING: u32 = 0x1100;
const VOWELS: u32 = 0x1161;
const TRAILING: u32 = 0x11A7;

fn decompose(c: char, compatible: bool, out: &mut Vec<char>) {
    if c.is_ascii() {
        return out.push(c);
    }
    let code = c as u32;
    if (SYLLABLES..SYLLABLES + 11172).contains(&code) {
        let n = code - SYLLABLES;
        out.extend([LEADING + n / 588, VOWELS + n % 588 / 28].into_iter().filter_map(char::from_u32));
        if n % 28 > 0 {
            out.extend(char::from_u32(TRAILING + n % 28));
        }
        return;
    }
    let t = tables();
    match t.parts.binary_search_by_key(&code, |p| p[0]) {
        Ok(i) if compatible || t.parts[i][1] & COMPATIBLE == 0 => {
            let place = |i: usize| (t.parts[i][1] & !(COMPATIBLE | EXCLUDED)) as usize;
            for part in &t.text[place(i)..place(i + 1)] {
                decompose(*part, compatible, out);
            }
        }
        _ => out.push(c),
    }
}

fn compose(a: char, b: char) -> Option<char> {
    let (x, y) = (a as u32, b as u32);
    if (LEADING..LEADING + 19).contains(&x) && (VOWELS..VOWELS + 21).contains(&y) {
        return char::from_u32(SYLLABLES + ((x - LEADING) * 21 + y - VOWELS) * 28);
    }
    let is_open = (SYLLABLES..SYLLABLES + 11172).contains(&x) && (x - SYLLABLES) % 28 == 0;
    if is_open && (TRAILING + 1..TRAILING + 28).contains(&y) {
        return char::from_u32(x + y - TRAILING);
    }
    tables().pairs.get(&(a, b)).copied()
}

pub fn normalize(text: &str, form: Form) -> String {
    if text.is_ascii() {
        return text.to_owned();
    }
    let mut chars = Vec::with_capacity(text.len());
    for c in text.chars() {
        decompose(c, matches!(form, Form::Nfkc | Form::Nfkd), &mut chars);
    }
    // Marks after a letter are ordered by their classes, those of one class stay in their order.
    for marks in chars.chunk_by_mut(|a, b| class(*a) != 0 && class(*b) != 0) {
        if marks.len() > 1 {
            marks.sort_by_key(|c| class(*c));
        }
    }
    if matches!(form, Form::Nfd | Form::Nfkd) {
        return chars.into_iter().collect();
    }
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut starter = None;
    let mut last_class = 0;
    for c in chars {
        let own = class(c);
        if let Some(at) = starter {
            // Nothing between them may have the same or a higher class.
            let next_to = out.len() == at + 1;
            if next_to || (last_class < own && last_class != 0) {
                if let Some(whole) = compose(out[at], c) {
                    out[at] = whole;
                    continue;
                }
            }
        }
        if own == 0 {
            starter = Some(out.len());
        }
        last_class = own;
        out.push(c);
    }
    out.into_iter().collect()
}

/// A character set in which every character is one byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Charset(usize);

/// The names in the order of the tables.
const CHARSETS: [&str; 27] = [
    "LATIN1", "LATIN2", "LATIN3", "LATIN4", "LATIN5", "LATIN6", "LATIN7", "LATIN8", "LATIN9", "LATIN10", "ISO_8859_5",
    "ISO_8859_6", "ISO_8859_7", "ISO_8859_8", "WIN1250", "WIN1251", "WIN1252", "WIN1253", "WIN1254", "WIN1255", "WIN1256",
    "WIN1257", "WIN1258", "WIN866", "WIN874", "KOI8R", "KOI8U",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    OneByte(Charset),
    /// One that PostgreSQL knows and this database does not.
    Other(&'static str),
}

impl Encoding {
    /// An encoding by one of the names that PostgreSQL knows. Only letters and digits count.
    pub fn named(name: &str) -> Option<Encoding> {
        let clean: String = name.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect();
        let short = match clean.as_str() {
            "utf8" | "unicode" => return Some(Encoding::Utf8),
            "abc" | "tcvn" | "tcvn5712" | "vscii" => "win1258",
            "alt" => "win866",
            "win" => "win1251",
            "koi8" => "koi8r",
            "iso88591" => "latin1",
            "iso88592" => "latin2",
            "iso88593" => "latin3",
            "iso88594" => "latin4",
            "iso88599" => "latin5",
            "iso885910" => "latin6",
            "iso885913" => "latin7",
            "iso885914" => "latin8",
            "iso885915" => "latin9",
            "iso885916" => "latin10",
            "sqlascii" => return Some(Encoding::Other("SQL_ASCII")),
            "eucjp" => return Some(Encoding::Other("EUC_JP")),
            "euccn" => return Some(Encoding::Other("EUC_CN")),
            "euckr" => return Some(Encoding::Other("EUC_KR")),
            "euctw" => return Some(Encoding::Other("EUC_TW")),
            "eucjis2004" => return Some(Encoding::Other("EUC_JIS_2004")),
            "sjis" | "mskanji" | "shiftjis" | "win932" | "windows932" => return Some(Encoding::Other("SJIS")),
            "shiftjis2004" => return Some(Encoding::Other("SHIFT_JIS_2004")),
            "big5" | "win950" | "windows950" => return Some(Encoding::Other("BIG5")),
            "gbk" | "win936" | "windows936" => return Some(Encoding::Other("GBK")),
            "uhc" | "win949" | "windows949" => return Some(Encoding::Other("UHC")),
            "gb18030" => return Some(Encoding::Other("GB18030")),
            "johab" => return Some(Encoding::Other("JOHAB")),
            "muleinternal" => return Some(Encoding::Other("MULE_INTERNAL")),
            other => other,
        };
        let short = short.strip_prefix("windows").map_or(short.to_owned(), |number| format!("win{number}"));
        let same = |n: &&str| n.replace('_', "").eq_ignore_ascii_case(&short);
        Some(Encoding::OneByte(Charset(CHARSETS.iter().position(|n| same(&n))?)))
    }

    /// An encoding by PostgreSQL's number for it, from 0 to 41.
    pub fn numbered(n: usize) -> Encoding {
        const NAMES: [&str; 42] = [
            "SQL_ASCII", "EUC_JP", "EUC_CN", "EUC_KR", "EUC_TW", "EUC_JIS_2004", "UTF8", "MULE_INTERNAL", "LATIN1", "LATIN2",
            "LATIN3", "LATIN4", "LATIN5", "LATIN6", "LATIN7", "LATIN8", "LATIN9", "LATIN10", "WIN1256", "WIN1258", "WIN866",
            "WIN874", "KOI8R", "WIN1251", "WIN1252", "ISO_8859_5", "ISO_8859_6", "ISO_8859_7", "ISO_8859_8", "WIN1250",
            "WIN1253", "WIN1254", "WIN1255", "WIN1257", "KOI8U", "SJIS", "BIG5", "GBK", "UHC", "GB18030", "JOHAB",
            "SHIFT_JIS_2004",
        ];
        Encoding::named(NAMES[n]).expect("all names are known")
    }

    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF8",
            Encoding::OneByte(set) => CHARSETS[set.0],
            Encoding::Other(name) => name,
        }
    }

    /// The character set that texts must be converted to and from, or `None` if they stay as they are.
    pub fn charset(self) -> Option<Charset> {
        match self {
            Encoding::OneByte(set) => Some(set),
            _ => None,
        }
    }
}

impl Charset {
    fn table(self) -> &'static [u8] {
        &tables().charsets[self.0 * 256..][..256]
    }

    pub fn to_char(self, byte: u8) -> Option<char> {
        if byte < 0x80 {
            return Some(byte as char);
        }
        let at = (byte as usize - 0x80) * 2;
        let code = u16::from_le_bytes([self.table()[at], self.table()[at + 1]]);
        char::from_u32(code as u32).filter(|c| *c != '\0')
    }

    pub fn to_byte(self, c: char) -> Option<u8> {
        if c.is_ascii() {
            return Some(c as u8);
        }
        let code = u16::try_from(c as u32).ok()?.to_le_bytes();
        self.table().chunks(2).position(|pair| pair == code).map(|i| i as u8 + 0x80)
    }

    /// The text that `bytes` are. A zero byte is never valid.
    pub fn decode(self, bytes: &[u8]) -> Result<String> {
        let name = CHARSETS[self.0];
        if bytes.contains(&0) {
            return Err(DovetailError::sql("22021", format!("invalid byte sequence for encoding \"{name}\"")));
        }
        let char = |b: &u8| {
            self.to_char(*b).ok_or_else(|| {
                let message = format!("byte 0x{b:02x} in encoding \"{name}\" has no equivalent in encoding \"UTF8\"");
                DovetailError::sql("22P05", message)
            })
        };
        bytes.iter().map(char).collect()
    }

    pub fn encode(self, text: &str) -> Result<Vec<u8>> {
        let byte = |c: char| {
            self.to_byte(c).ok_or_else(|| {
                let message = format!("character \"{c}\" has no equivalent in encoding \"{}\"", CHARSETS[self.0]);
                DovetailError::sql("22P05", message)
            })
        };
        text.chars().map(byte).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_forms() {
        for (text, nfc, nfd, nfkc, nfkd) in [
            ("é", "é", "e\u{301}", "é", "e\u{301}"),
            ("ﬁ", "ﬁ", "ﬁ", "fi", "fi"),
            ("한", "한", "\u{1112}\u{1161}\u{11ab}", "한", "\u{1112}\u{1161}\u{11ab}"),
            ("a\u{323}\u{307}", "ạ\u{307}", "a\u{323}\u{307}", "ạ\u{307}", "a\u{323}\u{307}"),
            ("a\u{307}\u{323}", "ạ\u{307}", "a\u{323}\u{307}", "ạ\u{307}", "a\u{323}\u{307}"),
            ("\u{958}", "\u{915}\u{93c}", "\u{915}\u{93c}", "\u{915}\u{93c}", "\u{915}\u{93c}"),
            ("İğ", "İğ", "I\u{307}g\u{306}", "İğ", "I\u{307}g\u{306}"),
        ] {
            let found = [Form::Nfc, Form::Nfd, Form::Nfkc, Form::Nfkd].map(|form| normalize(text, form));
            assert_eq!(found, [nfc, nfd, nfkc, nfkd], "{text}");
        }
    }

    #[test]
    fn encodings() {
        let Some(Encoding::OneByte(turkish)) = Encoding::named("iso-8859-9") else { panic!() };
        assert_eq!("ığİş".chars().map(|c| turkish.to_byte(c)).collect::<Vec<_>>(), [0xfd, 0xf0, 0xdd, 0xfe].map(Some));
        assert_eq!(turkish.to_char(0xfd), Some('ı'));
        assert_eq!(turkish.to_byte('日'), None);
        assert_eq!(Encoding::named("Windows-1254").map(Encoding::name), Some("WIN1254"));
        assert_eq!(Encoding::named("nonsense"), None);
    }
}
