//! The stem of an English word by the rules of the Porter2 algorithm, and the words that are too
//! common to search for.

pub const STOP_WORDS: &str = "i me my myself we our ours ourselves you your yours yourself yourselves he him his himself she her \
    hers herself it its itself they them their theirs themselves what which who whom this that these those am is are was were be \
    been being have has had having do does did doing a an the and but if or because as until while of at by for with about against \
    between into through during before after above below to from up down in out on off over under again further then once here \
    there when where why how all any both each few more most other some such no nor not only own same so than too very s t can \
    will just don should now";

struct Word {
    /// `Y` is a `y` that stands for a consonant.
    letters: Vec<char>,
    r1: usize,
    r2: usize,
}

fn is_vowel(c: char) -> bool {
    matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y')
}

impl Word {
    fn ends(&self, suffix: &str) -> bool {
        let mut rest = self.letters.iter().rev();
        suffix.chars().rev().all(|c| rest.next() == Some(&c))
    }

    /// The first of the suffixes that it ends with. Longer ones come first.
    fn suffix<'s>(&self, suffixes: &[&'s str]) -> Option<&'s str> {
        suffixes.iter().copied().find(|s| self.ends(s))
    }

    fn start_of(&self, suffix: &str) -> usize {
        self.letters.len() - suffix.len()
    }

    fn replace(&mut self, suffix: &str, with: &str) {
        self.letters.truncate(self.letters.len() - suffix.len());
        self.letters.extend(with.chars());
    }

    fn has_vowel_before(&self, end: usize) -> bool {
        self.letters[..end].iter().any(|c| is_vowel(*c))
    }

    /// If what is before `end` ends with a short syllable.
    fn is_short_at(&self, end: usize) -> bool {
        match self.letters[..end] {
            [.., a, b, c] => !is_vowel(a) && is_vowel(b) && !is_vowel(c) && !matches!(c, 'w' | 'x' | 'Y'),
            [a, b] => is_vowel(a) && !is_vowel(b),
            _ => false,
        }
    }
}

/// The place after the first consonant that follows a vowel.
fn region(letters: &[char], from: usize) -> usize {
    let vowel = (from..letters.len()).find(|i| is_vowel(letters[*i]));
    let consonant = vowel.and_then(|v| (v + 1..letters.len()).find(|i| !is_vowel(letters[*i])));
    consonant.map_or(letters.len(), |i| i + 1)
}

pub fn stem(word: &str) -> String {
    if word.chars().count() <= 2 {
        return word.to_owned();
    }
    let special = match word {
        "skis" => "ski",
        "skies" => "sky",
        "dying" => "die",
        "lying" => "lie",
        "tying" => "tie",
        "idly" => "idl",
        "gently" => "gentl",
        "ugly" => "ugli",
        "early" => "earli",
        "only" => "onli",
        "singly" => "singl",
        "sky" | "news" | "howe" | "atlas" | "cosmos" | "bias" | "andes" => word,
        _ => "",
    };
    if !special.is_empty() {
        return special.to_owned();
    }
    let mut letters: Vec<char> = word.strip_prefix('\'').unwrap_or(word).chars().collect();
    for i in 0..letters.len() {
        if letters[i] == 'y' && (i == 0 || is_vowel(letters[i - 1])) {
            letters[i] = 'Y';
        }
    }
    let start = ["gener", "commun", "arsen"].iter().find(|p| p.chars().zip(&letters).filter(|(a, b)| a == *b).count() == p.len());
    let r1 = start.map_or_else(|| region(&letters, 0), |p| p.len());
    let r2 = region(&letters, r1);
    let mut w = Word { letters, r1, r2 };
    steps(&mut w);
    w.letters.iter().map(|c| if *c == 'Y' { 'y' } else { *c }).collect()
}

fn steps(w: &mut Word) {
    // Step 0 and 1a
    if let Some(s) = w.suffix(&["'s'", "'s", "'"]) {
        w.replace(s, "");
    }
    match w.suffix(&["sses", "ied", "ies", "us", "ss", "s"]) {
        Some("sses") => w.replace("sses", "ss"),
        Some(s @ ("ied" | "ies")) => {
            let with = if w.start_of(s) > 1 { "i" } else { "ie" };
            w.replace(s, with);
        }
        Some("s") if w.letters.len() >= 2 && w.has_vowel_before(w.letters.len() - 2) => w.replace("s", ""),
        _ => {}
    }
    let now: String = w.letters.iter().collect();
    if matches!(&now[..], "inning" | "outing" | "canning" | "herring" | "earring" | "proceed" | "exceed" | "succeed") {
        return;
    }

    // Step 1b
    match w.suffix(&["eedly", "ingly", "edly", "eed", "ing", "ed"]) {
        Some(s @ ("eedly" | "eed")) => {
            if w.start_of(s) >= w.r1 {
                w.replace(s, "ee");
            }
        }
        Some(s) if w.has_vowel_before(w.start_of(s)) => {
            w.replace(s, "");
            if w.suffix(&["at", "bl", "iz"]).is_some() {
                w.letters.push('e');
            } else if matches!(w.letters[..], ['a' | 'e' | 'o', a, b] if a == b) {
                // `add`, `egg` and `off` keep both.
            } else if w.suffix(&["bb", "dd", "ff", "gg", "mm", "nn", "pp", "rr", "tt"]).is_some() {
                w.letters.pop();
            } else if w.r1 >= w.letters.len() && w.is_short_at(w.letters.len()) {
                w.letters.push('e');
            }
        }
        _ => {}
    }

    // Step 1c
    if let [_, .., before, 'y' | 'Y'] = w.letters[..] {
        if !is_vowel(before) {
            w.replace("y", "i");
        }
    }

    // Step 2
    const TWO: &[(&str, &str)] = &[
        ("ational", "ate"), ("fulness", "ful"), ("iveness", "ive"), ("ization", "ize"), ("ousness", "ous"), ("biliti", "ble"),
        ("lessli", "less"), ("tional", "tion"), ("alism", "al"), ("aliti", "al"), ("ation", "ate"), ("entli", "ent"),
        ("fulli", "ful"), ("iviti", "ive"), ("ousli", "ous"), ("abli", "able"), ("alli", "al"), ("anci", "ance"), ("ator", "ate"),
        ("enci", "ence"), ("izer", "ize"), ("bli", "ble"), ("ogi", "og"), ("li", ""),
    ];
    if let Some((s, with)) = TWO.iter().find(|(s, _)| w.ends(s)) {
        let start = w.start_of(s);
        let before = start.checked_sub(1).map(|i| w.letters[i]);
        let is_allowed = match *s {
            "ogi" => before == Some('l'),
            "li" => before.is_some_and(|c| "cdeghkmnrt".contains(c)),
            _ => true,
        };
        if start >= w.r1 && is_allowed {
            w.replace(s, with);
        }
    }

    // Step 3
    const THREE: &[(&str, &str)] = &[
        ("ational", "ate"), ("tional", "tion"), ("alize", "al"), ("ative", ""), ("icate", "ic"), ("iciti", "ic"), ("ical", "ic"),
        ("ness", ""), ("ful", ""),
    ];
    if let Some((s, with)) = THREE.iter().find(|(s, _)| w.ends(s)) {
        let start = w.start_of(s);
        if start >= w.r1 && (*s != "ative" || start >= w.r2) {
            w.replace(s, with);
        }
    }

    // Step 4
    const FOUR: &[&str] = &[
        "ement", "able", "ance", "ence", "ible", "ment", "ant", "ate", "ent", "ion", "ism", "iti", "ive", "ize", "ous", "al", "er", "ic",
    ];
    if let Some(s) = w.suffix(FOUR) {
        let start = w.start_of(s);
        if start >= w.r2 && (s != "ion" || matches!(w.letters[..start], [.., 's' | 't'])) {
            w.replace(s, "");
        }
    }

    // Step 5
    let last = w.letters.len().saturating_sub(1);
    match w.letters[..] {
        [.., 'e'] if last >= w.r2 || (last >= w.r1 && !w.is_short_at(last)) => w.replace("e", ""),
        [.., 'l', 'l'] if last >= w.r2 => w.replace("l", ""),
        _ => {}
    }
}
