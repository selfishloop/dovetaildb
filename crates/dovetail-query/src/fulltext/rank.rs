//! `ts_rank` and `ts_rank_cd`: how well a text matches a query. The steps and the precision of the
//! numbers are those of PostgreSQL, so that the results are the same.

use super::{holds, Lexeme, Operand, Place, TsQuery, TsVector};

const NOWHERE: Place = Place { at: 16383, weight: 0 };

fn length(vector: &TsVector) -> usize {
    vector.0.iter().map(|l| l.places.len().max(1)).sum()
}

/// The factor for the distance of two words.
fn nearness(distance: i32) -> f32 {
    if distance > 100 { 1e-30 } else { (1.0 / (1.005 + 0.05 * ((distance as f32 as f64) / 1.5 - 2.0).exp())) as f32 }
}

fn operands(query: &TsQuery) -> Vec<&Operand> {
    let mut all = query.operands();
    all.sort_by(|a, b| a.text.cmp(&b.text));
    all.dedup_by(|a, b| a.text == b.text);
    all
}

/// `weights` are those of `D`, `C`, `B` and `A`.
pub fn rank(weights: &[f32; 4], vector: &TsVector, query: &TsQuery, method: i64) -> f32 {
    use super::Node;
    if vector.0.is_empty() || query.0.is_none() {
        return 0.0;
    }
    let is_and = matches!(query.0, Some(Node::And(..) | Node::Phrase(..)));
    let all = operands(query);
    let mut result = if is_and && all.len() >= 2 { rank_and(weights, vector, &all) } else { rank_or(weights, vector, &all) };
    if result < 0.0 {
        result = 1e-20;
    }
    if method & 1 != 0 {
        result = (result as f64 / (((length(vector) + 1) as f64).ln() / 2f64.ln())) as f32;
    }
    if method & 2 != 0 {
        result /= length(vector) as f32;
    }
    if method & 8 != 0 {
        result /= vector.0.len() as f32;
    }
    if method & 16 != 0 {
        result = (result as f64 / (((vector.0.len() + 1) as f64).ln() / 2f64.ln())) as f32;
    }
    if method & 32 != 0 {
        result /= result + 1.0;
    }
    result
}

fn rank_and(weights: &[f32; 4], vector: &TsVector, all: &[&Operand]) -> f32 {
    let mut result = -1.0f32;
    // For every word the places of the last lexeme found for it.
    let mut places: Vec<Option<(Vec<Place>, bool)>> = vec![None; all.len()];
    for i in 0..all.len() {
        for lexeme in vector.found(all[i]) {
            let is_known = !lexeme.places.is_empty();
            let own = if is_known { lexeme.places.clone() } else { vec![NOWHERE] };
            for (other, other_known) in places[..i].iter().flatten() {
                for a in &own {
                    for b in other {
                        let mut distance = (a.at as i32 - b.at as i32).abs();
                        if distance == 0 && is_known && *other_known {
                            continue;
                        }
                        if distance == 0 {
                            distance = 16384;
                        }
                        let product = weights[a.weight as usize] * weights[b.weight as usize] * nearness(distance);
                        let one = (product as f64).sqrt() as f32;
                        result = if result < 0.0 { one } else { (1.0 - (1.0 - result as f64) * (1.0 - one as f64)) as f32 };
                    }
                }
            }
            places[i] = Some((own, is_known));
        }
    }
    result
}

fn rank_or(weights: &[f32; 4], vector: &TsVector, all: &[&Operand]) -> f32 {
    let mut result = 0.0f32;
    for operand in all {
        for lexeme in vector.found(operand) {
            let none = [Place { at: 0, weight: 0 }];
            let places: &[Place] = if lexeme.places.is_empty() { &none } else { &lexeme.places };
            let (mut sum, mut best, mut best_at) = (0.0f32, -1.0f32, 0);
            for (i, place) in places.iter().enumerate() {
                let weight = weights[place.weight as usize];
                sum += weight / ((i + 1) * (i + 1)) as f32;
                if weight > best {
                    (best, best_at) = (weight, i);
                }
            }
            let one = best + sum - best / ((best_at + 1) * (best_at + 1)) as f32;
            result = (result as f64 + one as f64 / 1.64493406685) as f32;
        }
    }
    if all.is_empty() { result } else { result / all.len() as f32 }
}

/// A place in the text with the numbers of the operands that are there.
struct Spot {
    place: Place,
    operands: Vec<usize>,
}

/// The rank by how near to each other the words are that match together.
pub fn rank_cover(weights: &[f32; 4], vector: &TsVector, query: &TsQuery, method: i64) -> f32 {
    let Some(root) = &query.0 else { return 0.0 };
    let all = query.operands();
    let mut spots: Vec<Spot> = vec![];
    for (i, operand) in all.iter().enumerate() {
        let places = vector.found(operand).iter().flat_map(|l: &Lexeme| &l.places);
        spots.extend(places.filter(|p| operand.allows(p.weight)).map(|p| Spot { place: *p, operands: vec![i] }));
    }
    spots.sort_by_key(|s| s.place);
    spots.dedup_by(|b, a| {
        let is_same = a.place.at == b.place.at;
        if is_same {
            a.operands.append(&mut b.operands);
        }
        is_same
    });
    let covers = |spots: &[Spot]| {
        let places = |operand: &Operand| {
            let is_there = |s: &&Spot| s.operands.iter().any(|i| all[*i] == operand);
            let at: Vec<u16> = spots.iter().filter(is_there).map(|s| s.place.at).collect();
            (!at.is_empty(), at)
        };
        holds(root, &places)
    };
    let (mut total, mut distances, mut before, mut count) = (0.0f64, 0.0f64, 0.0f64, 0);
    let mut start = 0;
    while let Some(end) = (start..spots.len()).find(|end| covers(&spots[start..=*end])) {
        let Some(begin) = (start..=end).rev().find(|begin| covers(&spots[*begin..=end])) else {
            start += 1;
            continue;
        };
        let inverse: f64 = spots[begin..=end].iter().map(|s| 1.0 / weights[s.place.weight as usize] as f64).sum();
        let own = (end - begin + 1) as f64 / inverse;
        let (first, last) = (spots[begin].place.at as i64, spots[end].place.at as i64);
        let mut noise = (last - first) - (end - begin) as i64;
        if noise < 0 {
            noise = (end - begin) as i64 / 2;
        }
        total += own / (1 + noise) as f64;
        let middle = (first + last) as f64 / 2.0;
        if count > 0 && middle > before {
            distances += 1.0 / (middle - before);
        }
        before = middle;
        count += 1;
        start = begin + 1;
    }
    if method & 1 != 0 {
        total /= ((length(vector) + 1) as f64).ln();
    }
    if method & 2 != 0 && length(vector) > 0 {
        total /= length(vector) as f64;
    }
    if method & 4 != 0 && count > 0 && distances > 0.0 {
        total /= count as f64 / distances;
    }
    if method & 8 != 0 && !vector.0.is_empty() {
        total /= vector.0.len() as f64;
    }
    if method & 16 != 0 && !vector.0.is_empty() {
        total /= ((vector.0.len() + 1) as f64).ln() / 2f64.ln();
    }
    if method & 32 != 0 {
        total /= total + 1.0;
    }
    total as f32
}
