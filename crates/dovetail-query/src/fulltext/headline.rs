//! `ts_headline`: the parts of a text that show best what a query has found, with its words marked.
//! Which parts are chosen follows the steps of PostgreSQL.

use dovetail_common::{DovetailError, Result};

use super::split::{pieces, Kind};
use super::{ends, holds, Config, Node, Operand, TsQuery, MAX_LEXEME, MAX_POSITION};

fn wrong<T>(message: String) -> Result<T> {
    Err(DovetailError::sql("22023", message))
}

struct Options {
    min_words: i32,
    max_words: i32,
    short_word: i32,
    max_fragments: i32,
    all: bool,
    start: String,
    stop: String,
    delimiter: String,
}

impl Options {
    fn new(text: &str) -> Result<Options> {
        let mut o = Options {
            min_words: 15,
            max_words: 35,
            short_word: 3,
            max_fragments: 0,
            all: false,
            start: "<b>".into(),
            stop: "</b>".into(),
            delimiter: " ... ".into(),
        };
        let Some(given) = settings(text) else {
            return Err(DovetailError::sql("42601", format!("invalid parameter list format: \"{text}\"")));
        };
        for (name, value) in given {
            let number = || match value.trim().parse::<i64>() {
                Ok(n) => i32::try_from(n).or_else(|_| Err(DovetailError::sql("22003", format!("value \"{value}\" is out of range for type integer")))),
                Err(_) => Err(DovetailError::sql("22P02", format!("invalid input syntax for type integer: \"{value}\""))),
            };
            match name.to_ascii_lowercase().as_str() {
                "maxwords" => o.max_words = number()?,
                "minwords" => o.min_words = number()?,
                "shortword" => o.short_word = number()?,
                "maxfragments" => o.max_fragments = number()?,
                "startsel" => o.start = value,
                "stopsel" => o.stop = value,
                "fragmentdelimiter" => o.delimiter = value,
                "highlightall" => o.all = matches!(value.to_ascii_lowercase().as_str(), "1" | "on" | "true" | "t" | "y" | "yes"),
                _ => return wrong(format!("unrecognized headline parameter: \"{name}\"")),
            }
        }
        if !o.all {
            if o.min_words >= o.max_words {
                return wrong("MinWords must be less than MaxWords".into());
            }
            if o.min_words <= 0 {
                return wrong("MinWords must be positive".into());
            }
            if o.short_word < 0 {
                return wrong("ShortWord must be >= 0".into());
            }
            if o.max_fragments < 0 {
                return wrong("MaxFragments must be >= 0".into());
            }
        }
        Ok(o)
    }
}

/// `Name = value, Name = "value"`
fn settings(text: &str) -> Option<Vec<(String, String)>> {
    let text: Vec<char> = text.chars().collect();
    let (mut at, mut all) = (0, vec![]);
    let get = |i: usize| text.get(i).copied();
    let blanks = |at: &mut usize, also: char| {
        while get(*at).is_some_and(|c| c.is_whitespace() || c == also) {
            *at += 1;
        }
    };
    // Up to the quote, which is there twice if it is part of the text.
    let quoted = |at: &mut usize, quote: char| {
        let mut out = String::new();
        loop {
            let c = get(*at)?;
            *at += 1;
            if c == quote || c == '\\' && quote == '\'' {
                match get(*at) {
                    Some(next) if next == c => *at += 1,
                    _ if c == quote => return Some(out),
                    _ => {}
                }
            }
            out.push(c);
        }
    };
    loop {
        blanks(&mut at, ',');
        let Some(first) = get(at) else { return Some(all) };
        let mut name = String::new();
        if first == '"' {
            at += 1;
            name = quoted(&mut at, '"')?;
        } else {
            // Whatever the first character is, it belongs to the name.
            while let Some(c) = get(at).filter(|c| name.is_empty() || !c.is_whitespace() && *c != '=') {
                name.push(c);
                at += 1;
            }
        }
        blanks(&mut at, ' ');
        if get(at)? != '=' {
            return None;
        }
        at += 1;
        blanks(&mut at, ' ');
        if get(at) == Some('E') && get(at + 1) == Some('\'') {
            at += 1;
        }
        let value = match get(at)? {
            quote @ ('\'' | '"') => {
                at += 1;
                quoted(&mut at, quote)?
            }
            _ => {
                let mut value = String::new();
                while let Some(c) = get(at).filter(|c| !c.is_whitespace() && *c != ',') {
                    value.push(c);
                    at += 1;
                }
                value
            }
        };
        all.push((name, value));
    }
}

struct Word<'q> {
    kind: Kind,
    text: String,
    at: u16,
    /// What it is found by.
    item: Option<&'q Operand>,
    /// The same word again, for another operand of the query
    repeated: bool,
    is_in: bool,
}

impl Word<'_> {
    fn counts(&self) -> bool {
        !matches!(self.kind, Kind::Space | Kind::Tag | Kind::Url | Kind::HyphenWord | Kind::HyphenNumWord)
    }

    fn is_interesting(&self) -> bool {
        self.item.is_some() && !self.repeated
    }
}

/// Places where a part of the query ends that must be there, and how long before that it starts.
struct Location {
    ends: Vec<u16>,
    width: u16,
}

/// Several parts must all be there. `None` if the query does not match.
fn locations(node: &Node, places: super::Places) -> Option<Vec<Location>> {
    match node {
        Node::Stop => None,
        Node::Value(operand) => match places(operand) {
            (true, at) => Some(vec![Location { ends: at, width: 0 }]),
            _ => None,
        },
        Node::Not(inner) => if locations(inner, places).is_some() { None } else { Some(vec![]) },
        Node::And(l, r) => {
            let mut all = locations(l, places)?;
            all.extend(locations(r, places)?);
            Some(all)
        }
        Node::Or(l, r) => match (locations(l, places), locations(r, places)) {
            (None, None) => None,
            (Some(l), Some(r)) if !l.is_empty() && !r.is_empty() => {
                let mut all = vec![];
                for (l, r) in l.iter().flat_map(|l| r.iter().map(move |r| (l, r))) {
                    let mut at = [&l.ends[..], &r.ends[..]].concat();
                    at.sort_unstable();
                    at.dedup();
                    all.push(Location { ends: at, width: l.width.max(r.width) });
                }
                Some(all)
            }
            (l, r) => l.filter(|l| !l.is_empty()).or(r.filter(|r| !r.is_empty())).or(Some(vec![])),
        },
        Node::Phrase(..) => {
            let found = ends(node, places)?;
            Some(if found.negated { vec![] } else { vec![Location { ends: found.at, width: found.width }] })
        }
    }
}

fn places_in<'w>(words: &'w [Word], items: &'w [usize]) -> impl Fn(&Operand) -> (bool, Vec<u16>) + 'w {
    move |operand| {
        let is_own = |i: &&usize| words[**i].item.is_some_and(|own| std::ptr::eq(own, operand));
        let mut at: Vec<u16> = items.iter().filter(is_own).map(|i| words[*i].at).collect();
        at.dedup();
        (!at.is_empty(), at)
    }
}

struct Headline<'q> {
    words: Vec<Word<'q>>,
    /// The words that have an `item`
    items: Vec<usize>,
    options: Options,
}

/// A part of the text around words of the query.
struct Cover {
    start: usize,
    end: usize,
    words: i32,
    items: i32,
    is_done: bool,
}

impl Headline<'_> {
    /// The next shortest part from the position `next` on that matches the query.
    fn cover(&self, root: &Node, locations: &[Location], next: &mut i32) -> Option<(usize, usize)> {
        let mut from = *next;
        loop {
            let mut end = -1;
            for l in locations {
                let first = l.ends.partition_point(|e| (*e as i32) < from);
                end = end.max(*l.ends.get(first)? as i32);
            }
            if end < 0 {
                return None;
            }
            let start = locations.iter().map(|l| {
                let count = l.ends.partition_point(|e| *e as i32 - l.width as i32 <= end);
                count.checked_sub(1).map_or(-1, |last| l.ends[last] as i32 - l.width as i32)
            });
            let start = start.min().unwrap_or(-1).max(from);
            let first = self.items.partition_point(|i| (self.words[*i].at as i32) < start);
            let after = self.items.partition_point(|i| self.words[*i].at as i32 <= end);
            if first < after && holds(root, &places_in(&self.words, &self.items[first..after])) {
                *next = start + 1;
                return Some((self.items[first], self.items[after - 1]));
            }
            from = start + 1;
        }
    }

    /// Short words and numbers are no good start or end.
    fn is_bad_end(&self, i: usize) -> bool {
        let word = &self.words[i];
        let is_bad = !word.counts() || matches!(word.kind, Kind::Number | Kind::Protocol | Kind::Entity) || word.text.len() as i64 <= self.options.short_word as i64;
        is_bad && !word.is_interesting()
    }

    fn mark(&mut self, start: usize, end: usize) {
        for word in &mut self.words[start..end] {
            word.is_in = !word.repeated;
        }
    }

    /// The end of the first `MinWords` words.
    fn beginning(&self) -> usize {
        let mut count = 0;
        let is_enough = |w: &Word| {
            let is_enough = count >= self.options.min_words;
            count += w.counts() as i32;
            is_enough
        };
        self.words.iter().position(is_enough).unwrap_or(self.words.len())
    }

    /// One part, from the best cover.
    fn mark_words(&mut self, covers: &[(usize, usize)]) {
        let (min, max) = (self.options.min_words, self.options.max_words);
        // Whether the cover is in it, the number of items, start and end
        let mut best: Option<(bool, i32, usize, usize)> = None;
        for &(p, q) in covers {
            let (mut count, mut items, mut start, mut end) = (0, 0, p, p);
            let mut i = p;
            while i <= q && count < max {
                count += self.words[i].counts() as i32;
                items += self.words[i].is_interesting() as i32;
                end = i;
                i += 1;
            }
            if count < max {
                i -= 1;
                while i < self.words.len() && count < max {
                    if i > q {
                        count += self.words[i].counts() as i32;
                        items += self.words[i].is_interesting() as i32;
                    }
                    end = i;
                    if !self.is_bad_end(i) && count >= min {
                        break;
                    }
                    i += 1;
                }
                if count < min {
                    // The text ends here, so there must be more in front of it.
                    start = 0;
                    for i in (0..p).rev() {
                        count += self.words[i].counts() as i32;
                        items += self.words[i].is_interesting() as i32;
                        if count >= max || !self.is_bad_end(i) && count >= min {
                            start = i;
                            break;
                        }
                    }
                }
            } else {
                let mut i = i.min(q);
                while count > min && self.is_bad_end(i) {
                    count -= self.words[i].counts() as i32;
                    items -= self.words[i].is_interesting() as i32;
                    i -= 1;
                    end = i;
                }
            }
            let has_cover = start <= p && end >= q;
            let is_better = best.is_none_or(|(had_cover, had, _, last)| {
                (has_cover, items) > (had_cover, had) || (has_cover, items) == (had_cover, had) && !self.is_bad_end(end) && self.is_bad_end(last)
            });
            if is_better {
                best = Some((has_cover, items, start, end));
            }
        }
        let (start, end) = best.map_or_else(|| (0, self.beginning()), |(_, _, start, end)| (start, end + 1));
        self.mark(start, end);
    }

    /// Several parts, those with the most words of the query first.
    fn mark_fragments(&mut self, found: &[(usize, usize)]) {
        let max = self.options.max_words;
        let mut covers = vec![];
        for &(p, q) in found {
            let mut start = p;
            while start <= q {
                let cover = self.fragment(start, q);
                start = cover.end + 1;
                covers.push(cover);
            }
        }
        let mut is_empty = true;
        for _ in 0..self.options.max_fragments {
            let open = covers.iter().enumerate().filter(|(_, c)| !c.is_done && c.items >= 0);
            let Some(best) = open.min_by_key(|(_, c)| (-c.items, c.words)).map(|(i, _)| i) else { break };
            let Cover { mut start, mut end, words: mut count, .. } = covers[best];
            covers[best].is_done = true;
            if count < max {
                let most = (max - count) / 2;
                let mut added = 0;
                let first = start;
                while start > 0 && added < most && !self.words[start - 1].is_in {
                    start -= 1;
                    added += self.words[start].counts() as i32;
                }
                count += added;
                while start < first && self.is_bad_end(start) {
                    count -= self.words[start].counts() as i32;
                    start += 1;
                }
                let last = end;
                while end + 1 < self.words.len() && count < max && !self.words[end + 1].is_in {
                    end += 1;
                    count += self.words[end].counts() as i32;
                }
                while end > last && self.is_bad_end(end) {
                    end -= 1;
                }
            }
            self.mark(start, end + 1);
            is_empty = false;
            for c in &mut covers {
                c.is_done |= c.start <= end && c.end >= start;
            }
        }
        if is_empty {
            self.mark(0, self.beginning());
        }
    }

    /// A part of a cover that is not too long and has words of the query at both ends.
    fn fragment(&self, start: usize, last: usize) -> Cover {
        let start = (start..=last).find(|i| self.words[*i].is_interesting()).unwrap_or(last);
        let (mut end, mut i) = (last, start);
        let (mut count, mut items) = (0, 0);
        while i <= last && count < self.options.max_words {
            count += self.words[i].counts() as i32;
            items += self.words[i].is_interesting() as i32;
            i += 1;
        }
        if last > i {
            end = i;
            for i in (start..=i).rev() {
                end = i;
                if self.words[i].is_interesting() {
                    break;
                }
                count -= self.words[i].counts() as i32;
            }
        }
        Cover { start, end, words: count, items, is_done: false }
    }

    fn text(&self) -> String {
        let o = &self.options;
        let (mut out, mut fragments, mut is_inside) = (String::new(), 0, false);
        for word in self.words.iter().filter(|w| !w.repeated) {
            if word.is_in && !is_inside {
                fragments += 1;
                if fragments > 1 {
                    out.push_str(&o.delimiter);
                }
            }
            is_inside = word.is_in;
            if !word.is_in {
                continue;
            }
            match word.kind {
                Kind::Tag if !o.all => out.push(' '),
                Kind::Url | Kind::HyphenWord | Kind::HyphenNumWord => {}
                _ if word.item.is_some() => out.extend([&o.start, &word.text, &o.stop].map(|s| &s[..])),
                _ => out.push_str(&word.text),
            }
        }
        out
    }
}

pub fn headline(config: Config, text: &str, query: &TsQuery, options: &str) -> Result<String> {
    let options = Options::new(options)?;
    let mut operands = query.operands();
    operands.reverse();
    let text: Vec<char> = text.chars().collect();
    let (mut words, mut items, mut at) = (vec![], vec![], 0u32);
    for (kind, range) in pieces(&text) {
        let word: String = text[range].iter().collect();
        let mut lexeme = None;
        if kind.is_searched() && word.len() <= MAX_LEXEME {
            at += 1;
            lexeme = config.lexeme(kind, &word);
        }
        let place = at.min(MAX_POSITION) as u16;
        let is_found = |o: &&&Operand| lexeme.as_ref().is_some_and(|l| if o.prefix { l.starts_with(&o.text) } else { *l == o.text });
        let mut found = operands.iter().filter(is_found).copied();
        let item = found.next();
        let others: Vec<&Operand> = found.collect();
        items.extend(item.map(|_| words.len()));
        words.push(Word { kind, text: word.clone(), at: place, item, repeated: false, is_in: false });
        for item in others {
            items.push(words.len());
            words.push(Word { kind, text: word.clone(), at: place, item: Some(item), repeated: true, is_in: false });
        }
    }
    let mut own = Headline { words, items, options };
    if own.options.all && own.options.max_fragments == 0 {
        own.mark(0, own.words.len());
        return Ok(own.text());
    }
    let mut covers = vec![];
    if let Some(root) = &query.0 {
        let found = locations(root, &places_in(&own.words, &own.items)).unwrap_or_default();
        let mut next = 0;
        while let Some(cover) = own.cover(root, &found, &mut next) {
            covers.push(cover);
        }
    }
    if own.options.max_fragments == 0 { own.mark_words(&covers) } else { own.mark_fragments(&covers) }
    Ok(own.text())
}
