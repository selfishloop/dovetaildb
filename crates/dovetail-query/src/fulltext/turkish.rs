//! The stem of a Turkish word by the Snowball algorithm of Evren (Kapusuz) Çilden, which removes the
//! endings of nouns and of nominal verbs from right to left.

pub const STOP_WORDS: &str = "acaba ama aslında az bazı belki biri birkaç birşey biz bu çok çünkü da daha de defa diye eğer en gibi \
    hem hep hepsi her hiç için ile ise kez ki kim mı mu mü nasıl ne neden nerde nerede nereye niçin niye o sanki şey siz şu tüm ve \
    veya ya yani";

fn is_vowel(c: char) -> bool {
    "aeıioöuü".contains(c)
}

/// High vowels, which change with the vowel before them.
fn is_high(c: char) -> bool {
    "ıiuü".contains(c)
}

struct Word {
    letters: Vec<char>,
    /// How many letters at the end have been read.
    read: usize,
    /// How many of them come after the ending that is read now.
    after: usize,
}

type Rule = fn(&mut Word) -> bool;

impl Word {
    /// The letter so many places before what has been read.
    fn before(&self, n: usize) -> Option<char> {
        self.letters.len().checked_sub(self.read + n + 1).map(|i| self.letters[i])
    }

    fn eat(&mut self, ending: &str) -> bool {
        let is_there = ending.chars().rev().enumerate().all(|(i, c)| self.before(i) == Some(c));
        if is_there {
            self.read += ending.chars().count();
        }
        is_there
    }

    fn one_of(&mut self, endings: &str) -> bool {
        endings.split(' ').any(|e| self.eat(e))
    }

    /// The first rule that fits. What a rule removed before it failed stays removed.
    fn any(&mut self, rules: &[Rule]) -> bool {
        let read = self.read;
        rules.iter().any(|rule| {
            self.read = read;
            rule(self)
        })
    }

    /// Applies a rule if it fits.
    fn maybe(&mut self, rule: Rule) -> bool {
        let read = self.read;
        if !rule(self) {
            self.read = read;
        }
        true
    }

    fn begin(&mut self) -> bool {
        self.after = self.read;
        true
    }

    /// Removes what was read since `begin`.
    fn remove(&mut self) -> bool {
        let len = self.letters.len();
        self.letters.drain(len - self.read..len - self.after);
        self.read = self.after;
        true
    }

    /// If the ending can follow the vowels before it.
    fn is_harmonic(&self) -> bool {
        let mut rest = self.letters[..self.letters.len() - self.read].iter().rev().copied().skip_while(|c| !is_vowel(*c));
        let allowed = match rest.next() {
            Some('a') => "aıou",
            Some('e') => "eiöü",
            Some('ı') => "aı",
            Some('i') => "ei",
            Some('o' | 'u') => "ou",
            Some('ö' | 'ü') => "öü",
            _ => return false,
        };
        rest.any(|c| allowed.contains(c))
    }

    /// The consonant that joins an ending to a vowel, if it is there. Else a consonant after a vowel must come.
    fn joined_by(&mut self, c: char) -> bool {
        let vowel_first = self.before(1).is_some_and(is_vowel);
        self.read += (self.before(0) == Some(c) && vowel_first) as usize;
        vowel_first
    }

    fn harmonic(&mut self, endings: &str) -> bool {
        self.is_harmonic() && self.one_of(endings)
    }
}

fn possessive(w: &mut Word) -> bool {
    if !w.one_of("mız miz muz müz nız niz nuz nüz m n") {
        return false;
    }
    let consonant_first = w.before(1).is_some_and(|c| !is_vowel(c));
    w.read += (w.before(0).is_some_and(is_high) && consonant_first) as usize;
    consonant_first
}

fn s_u(w: &mut Word) -> bool {
    w.harmonic("ı i u ü") && w.joined_by('s')
}

fn lar_i(w: &mut Word) -> bool {
    w.one_of("leri ları")
}

fn y_u(w: &mut Word) -> bool {
    w.harmonic("ı i u ü") && w.joined_by('y')
}

fn n_u(w: &mut Word) -> bool {
    w.harmonic("nı ni nu nü")
}

fn n_un(w: &mut Word) -> bool {
    w.harmonic("ın in un ün") && w.joined_by('n')
}

fn y_a(w: &mut Word) -> bool {
    w.harmonic("a e") && w.joined_by('y')
}

fn n_a(w: &mut Word) -> bool {
    w.harmonic("na ne")
}

fn d_a(w: &mut Word) -> bool {
    w.harmonic("da de ta te")
}

fn nd_a(w: &mut Word) -> bool {
    w.harmonic("nda nde")
}

fn d_an(w: &mut Word) -> bool {
    w.harmonic("dan den tan ten")
}

fn nd_an(w: &mut Word) -> bool {
    w.harmonic("ndan nden")
}

fn yl_a(w: &mut Word) -> bool {
    w.harmonic("la le") && w.joined_by('y')
}

fn nc_a(w: &mut Word) -> bool {
    w.harmonic("ca ce") && w.joined_by('n')
}

fn y_um(w: &mut Word) -> bool {
    w.harmonic("ım im um üm") && w.joined_by('y')
}

fn s_un(w: &mut Word) -> bool {
    w.harmonic("sın sin sun sün")
}

fn y_uz(w: &mut Word) -> bool {
    w.harmonic("ız iz uz üz") && w.joined_by('y')
}

fn sun_uz(w: &mut Word) -> bool {
    w.one_of("sınız siniz sunuz sünüz")
}

fn lar(w: &mut Word) -> bool {
    w.harmonic("ler lar")
}

fn n_uz(w: &mut Word) -> bool {
    w.harmonic("nız niz nuz nüz")
}

fn d_ur(w: &mut Word) -> bool {
    w.harmonic("tır tir tur tür dır dir dur dür")
}

fn y_du(w: &mut Word) -> bool {
    const PAST: &str = "tım tim tum tüm dım dim dum düm tın tin tun tün dın din dun dün tık tik tuk tük dık dik duk dük tı ti tu tü dı di du dü";
    w.harmonic(PAST) && w.joined_by('y')
}

fn y_sa(w: &mut Word) -> bool {
    w.one_of("sam san sak sem sen sek sa se") && w.joined_by('y')
}

fn y_mus(w: &mut Word) -> bool {
    w.harmonic("mış miş muş müş") && w.joined_by('y')
}

fn y_ken(w: &mut Word) -> bool {
    w.eat("ken") && w.joined_by('y')
}

/// Removes the endings of a nominal verb. False if the endings of nouns must stay.
fn verb_endings(w: &mut Word) -> bool {
    const PERSONS: &[Rule] = &[sun_uz, lar, y_um, s_un, y_uz, |_| true];
    w.begin();
    let read = w.read;
    let plural: Rule = |w| {
        lar(w) && w.remove() && w.maybe(|w| w.begin() && w.any(&[d_ur, y_du, y_sa, y_mus]))
    };
    let mut is_plural = false;
    let first: &[Rule] = &[|w| w.any(&[y_mus, y_du, y_sa, y_ken]), |w| w.one_of("casına cesine") && w.any(PERSONS) && y_mus(w)];
    let mut found = w.any(first);
    if !found {
        w.read = read;
        is_plural = plural(w);
        found = is_plural;
    }
    if !found {
        w.read = read;
        found = w.any(&[
            |w| n_uz(w) && w.any(&[y_du, y_sa]),
            |w| w.any(&[sun_uz, y_uz, s_un, y_um]) && w.remove() && w.maybe(|w| w.begin() && y_mus(w)),
            |w| d_ur(w) && w.remove() && w.maybe(|w| w.begin() && w.any(PERSONS) && y_mus(w)),
        ]);
    }
    if found {
        w.remove();
    }
    !is_plural
}

/// `-lar` and then a chain that ends with `-ki`
fn plural_and_ki(w: &mut Word) -> bool {
    w.begin() && lar(w) && w.remove() && before_ki(w)
}

/// An ending that says whose it is, and maybe the plural before it.
fn owner(w: &mut Word) -> bool {
    w.begin() && w.any(&[possessive, s_u]) && w.remove() && w.maybe(plural_and_ki)
}

fn removed_lar_i(w: &mut Word) -> bool {
    w.begin() && lar_i(w) && w.remove()
}

fn s_u_and_plural(w: &mut Word) -> bool {
    s_u(w) && w.remove() && w.maybe(plural_and_ki)
}

/// A chain of endings that ends with `-ki`
fn before_ki(w: &mut Word) -> bool {
    w.begin()
        && w.eat("ki")
        && w.any(&[
            |w| {
                d_a(w) && w.remove() && w.maybe(|w| {
                    w.begin()
                        && w.any(&[
                            |w| lar(w) && w.remove() && w.maybe(before_ki),
                            |w| possessive(w) && w.remove() && w.maybe(plural_and_ki),
                        ])
                })
            },
            |w| n_un(w) && w.remove() && w.maybe(|w| w.begin() && w.any(&[|w| lar_i(w) && w.remove(), owner, before_ki])),
            |w| nd_a(w) && w.any(&[|w| lar_i(w) && w.remove(), s_u_and_plural, before_ki]),
        ])
}

fn noun_endings(w: &mut Word) -> bool {
    w.any(&[
        |w| w.begin() && lar(w) && w.remove() && w.maybe(before_ki),
        |w| w.begin() && nc_a(w) && w.remove() && w.maybe(|w| w.any(&[removed_lar_i, owner, plural_and_ki])),
        |w| w.begin() && w.any(&[nd_a, n_a]) && w.any(&[|w| lar_i(w) && w.remove(), s_u_and_plural, before_ki]),
        |w| w.begin() && w.any(&[nd_an, n_u]) && w.any(&[s_u_and_plural, lar_i]),
        |w| {
            w.begin() && d_an(w) && w.remove() && w.maybe(|w| {
                w.begin()
                    && w.any(&[
                        |w| possessive(w) && w.remove() && w.maybe(plural_and_ki),
                        |w| lar(w) && w.remove() && w.maybe(before_ki),
                        before_ki,
                    ])
            })
        },
        |w| w.begin() && w.any(&[n_un, yl_a]) && w.remove() && w.maybe(|w| w.any(&[plural_and_ki, owner, before_ki])),
        removed_lar_i,
        before_ki,
        |w| {
            w.begin() && w.any(&[d_a, y_u, y_a]) && w.remove() && w.maybe(|w| {
                w.begin()
                    && w.any(&[|w| possessive(w) && w.remove() && w.maybe(|w| w.begin() && lar(w)), lar])
                    && w.remove()
                    && w.begin()
                    && before_ki(w)
            })
        },
        owner,
    ])
}

pub fn stem(word: &str) -> String {
    if word.chars().filter(|c| is_vowel(*c)).count() < 2 {
        return word.to_owned();
    }
    let mut w = Word { letters: word.chars().collect(), read: 0, after: 0 };
    let goes_on = verb_endings(&mut w);
    if goes_on {
        w.read = 0;
        noun_endings(&mut w);
    }
    let mut out: String = w.letters.into_iter().collect();
    if !goes_on || out == "ad" || out == "soyad" {
        return out;
    }
    // Such words have most likely lost a vowel of their own.
    if out.ends_with(['d', 'g']) {
        match out.chars().rev().find(|c| is_vowel(*c)) {
            Some('a' | 'ı') => out.push('ı'),
            Some('e' | 'i') => out.push('i'),
            Some('o' | 'u') => out.push('u'),
            Some(_) => out.push('ü'),
            None => {}
        }
    }
    let hard = match out.chars().last() {
        Some('b') => 'p',
        Some('c') => 'ç',
        Some('d') => 't',
        Some('ğ') => 'k',
        _ => return out,
    };
    out.pop();
    out.push(hard);
    out
}
