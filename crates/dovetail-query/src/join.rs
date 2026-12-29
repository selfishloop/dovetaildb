//! Joins by the values of keys. What does not fit in memory is divided by the keys into files, one
//! pair for the rows of both sides that can belong together.

use std::sync::Arc;

use dovetail_common::{check_query_canceled, memory, DovetailError, Result, Value};

use crate::checks::Partners;
use crate::eval::{Env, Emit, Scope};
use crate::exec::{accepts, hand_on, is_join, join_key, run_source};
use crate::parallel::scan_in_parts;
use crate::plan::*;
use crate::profile::key as key_of_step;
use crate::store::{push_row, Place, RowStore, Values};
use crate::value::{hash_key, KeyTable};

const NO_ROW: u32 = u32::MAX;
/// How many parts there are if the rows do not fit in memory. The first one stays there.
const PARTS: usize = 32;

/// Rows of one side of a join.
#[derive(Default)]
pub struct HashTable {
    /// The values for the slots of this side, one row after the other.
    bytes: Vec<u8>,
    /// Where each row ends.
    ends: Vec<usize>,
    keys: KeyTable,
    /// For each key its first and its last row.
    of_key: Vec<(u32, u32)>,
    /// For each row the next one with the same key.
    next: Vec<u32>,
    /// All parts but the first, if the rows did not fit in memory.
    rest: Vec<RowStore>,
}

impl HashTable {
    fn add<'v>(&mut self, key: Option<&[u8]>, values: impl Iterator<Item = &'v Value>) -> Result<()> {
        push_row(values, &mut self.bytes);
        self.added(key)
    }

    /// Notes the row whose bytes have just been added.
    fn added(&mut self, key: Option<&[u8]>) -> Result<()> {
        let number = u32::try_from(self.ends.len()).ok().filter(|n| *n != NO_ROW);
        let number = number.ok_or_else(|| DovetailError::sql("53200", "too many rows in a join"))?;
        self.ends.push(self.bytes.len());
        self.next.push(NO_ROW);
        let Some(key) = key else { return Ok(()) };
        let (place, is_new) = self.keys.add(key);
        if is_new {
            self.of_key.push((number, number));
        } else {
            let last = std::mem::replace(&mut self.of_key[place].1, number);
            self.next[last as usize] = number;
        }
        Ok(())
    }

    /// The numbers of the rows with a key, in the order in which they were added.
    pub fn with_key(&self, key: &[u8]) -> impl Iterator<Item = usize> + '_ {
        let mut at = self.keys.get(key).map_or(NO_ROW, |place| self.of_key[place].0);
        std::iter::from_fn(move || {
            let found = (at != NO_ROW).then_some(at as usize)?;
            at = self.next[found];
            Some(found)
        })
    }

    #[inline]
    pub(crate) fn has_key(&self, key: &[u8]) -> bool {
        self.keys.get(key).is_some()
    }

    pub(crate) fn len(&self) -> usize {
        self.ends.len()
    }

    /// Writes the values of a row into their slots.
    #[inline]
    pub fn read(&self, number: usize, slots: &[usize], row: &mut Row) -> Result<()> {
        let start = if number == 0 { 0 } else { self.ends[number - 1] };
        read_into(&self.bytes[start..self.ends[number]], slots, row)
    }

    /// About the memory that it takes.
    fn size(&self) -> usize {
        self.bytes.len() + self.ends.len() * 12 + self.of_key.len() * 8 + self.keys.size()
    }

    /// Whether all rows are in memory.
    pub fn is_whole(&self) -> bool {
        self.rest.is_empty()
    }
}

impl Drop for HashTable {
    fn drop(&mut self) {
        // The table of keys tells its own part.
        memory::taken(self.size() - self.keys.size());
    }
}

#[inline]
fn read_into(bytes: &[u8], slots: &[usize], row: &mut Row) -> Result<()> {
    let mut values = Values(bytes);
    for slot in slots {
        row[*slot] = values.value()?;
    }
    Ok(())
}

/// The part of a key. The table of keys uses other bits of the hash first.
fn part_of(key: &[u8]) -> usize {
    (hash_key(key) >> 27) as usize % PARTS
}

/// How a side of a join is read.
pub(crate) struct Side<'e> {
    pub source: &'e Source,
    pub keys: Vec<&'e Expr>,
    pub slots: &'e [usize],
    /// The number under which the rows are kept for the next time.
    pub id: Option<usize>,
    /// If rows are needed that match nothing, also those with NULL as a key.
    pub keeps_all: bool,
    /// Whether the rows may be divided if there are too many.
    pub may_divide: bool,
}

/// The rows that one of several threads has read, and their keys.
#[derive(Default)]
struct Found {
    /// For each row its values.
    bytes: Vec<u8>,
    keys: Vec<u8>,
    /// Where the values and the key of each row end, and if it has a key.
    ends: Vec<(usize, usize, bool)>,
}

impl Found {
    fn add<'v>(&mut self, key: Option<&[u8]>, values: impl Iterator<Item = &'v Value>) {
        push_row(values, &mut self.bytes);
        self.keys.extend_from_slice(key.unwrap_or_default());
        self.ends.push((self.bytes.len(), self.keys.len(), key.is_some()));
    }

    fn move_to(self, table: &mut HashTable) -> Result<()> {
        let mut start = (0, 0);
        for (bytes, key, has_key) in self.ends {
            table.bytes.extend_from_slice(&self.bytes[start.0..bytes]);
            table.added(has_key.then_some(&self.keys[start.1..key]))?;
            start = (bytes, key);
        }
        Ok(())
    }
}

/// Reads one side of a join, or takes the rows that are already known.
pub(crate) fn build(side: &Side, width: usize, parent: Option<&Scope>, env: &Env) -> Result<Arc<HashTable>> {
    if let Some(table) = side.id.and_then(|id| env.tables.borrow().get(&id).cloned()) {
        return Ok(table);
    }
    let mut table = HashTable::default();
    // Hash tables may be larger than other things, because dividing takes both sides twice.
    let most = if side.may_divide && !side.keys.is_empty() { env.memory * 2 } else { usize::MAX };
    // Every row that is needed, with its key if it has one.
    let read = |env: &Env, take: &mut dyn FnMut(Option<&[u8]>, &Row) -> Result<bool>| {
        let mut key = vec![];
        run_source(side.source, &mut vec![Value::Null; width], parent, env, &mut |row| {
            let has_key = !side.keys.is_empty() && join_key(side.keys.iter().copied(), &Scope::new(row, parent), env, &mut key)?;
            if !has_key && !side.keys.is_empty() && !side.keeps_all {
                return Ok(true);
            }
            take(has_key.then_some(&key[..]), row)
        })
    };
    let parts = match side.source {
        Source::Scan(scan) if scan.in_place => scan_in_parts(scan, vec![], parent, env, |env| {
            let mut found = Found::default();
            // More than this does not stay in memory, and the files are written by one thread.
            let is_whole = read(env, &mut |key, row| {
                found.add(key, side.slots.iter().map(|s| &row[*s]));
                Ok(found.bytes.len() <= most / 4)
            })?;
            Ok(is_whole.then_some(found))
        })?,
        _ => None,
    };
    let parts = parts.and_then(|parts| parts.into_iter().collect::<Option<Vec<Found>>>());
    if let Some(parts) = parts.filter(|parts| parts.iter().map(|p| p.bytes.len()).sum::<usize>() <= most / 2) {
        for part in parts {
            check_query_canceled()?;
            part.move_to(&mut table)?;
        }
        if table.size() > most {
            table = divide(&table)?;
        }
        return finished(table, side, env);
    }
    read(env, &mut |key, row| {
        let part = if table.rest.is_empty() { 0 } else { key.map_or(0, part_of) };
        let values = side.slots.iter().map(|s| &row[*s]);
        if part > 0 {
            table.rest[part - 1].push(values)?;
            return Ok(true);
        }
        table.add(key, values)?;
        if table.rest.is_empty() && table.size() > most {
            table = divide(&table)?;
        }
        Ok(true)
    })?;
    finished(table, side, env)
}

/// Keeps the table for the next time.
fn finished(mut table: HashTable, side: &Side, env: &Env) -> Result<Arc<HashTable>> {
    table.rest.iter_mut().try_for_each(RowStore::rest)?;
    let table = Arc::new(table);
    if let Some(id) = side.id {
        env.tables.borrow_mut().insert(id, table.clone());
    }
    Ok(table)
}

/// Moves the rows of all parts but the first to files.
#[cold]
fn divide(table: &HashTable) -> Result<HashTable> {
    let mut key_of_row: Vec<Option<u32>> = vec![None; table.len()];
    for (place, (first, _)) in table.of_key.iter().enumerate() {
        let mut at = *first;
        while at != NO_ROW {
            key_of_row[at as usize] = Some(place as u32);
            at = table.next[at as usize];
        }
    }
    let mut divided = HashTable::default();
    divided.rest = (1..PARTS).map(|_| RowStore::new(0)).collect();
    let mut start = 0;
    for (end, key) in table.ends.iter().zip(key_of_row) {
        let bytes = &table.bytes[start..*end];
        start = *end;
        let key = key.map(|place| table.keys.key(place as usize));
        match key.map_or(0, part_of) {
            0 => {
                divided.bytes.extend_from_slice(bytes);
                divided.added(key)?;
            }
            part => divided.rest[part - 1].push_bytes(bytes)?,
        }
    }
    Ok(divided)
}

struct Joiner<'a, 'p> {
    join: &'a Join,
    parent: Option<&'a Scope<'p>>,
    env: &'a Env<'a>,
    keeps_left: bool,
    keeps_right: bool,
}

impl Joiner<'_, '_> {
    /// Joins one row of the left side with those of the table that have its key.
    fn probe(&self, row: &mut Row, key: Option<&[u8]>, table: &HashTable, used: &mut [bool], sink: Emit) -> Result<bool> {
        let mut matched = false;
        let mut try_row = |row: &mut Row, i: usize| {
            table.read(i, &self.join.right_slots, row)?;
            if !accepts(&self.join.on, row, self.parent, self.env)? {
                return Ok(true);
            }
            matched = true;
            if self.keeps_right {
                used[i] = true;
            }
            hand_on(sink, row)
        };
        if self.join.keys.is_empty() {
            for i in 0..table.len() {
                if !try_row(row, i)? {
                    return Ok(false);
                }
            }
        } else if let Some(key) = key {
            for i in table.with_key(key) {
                if !try_row(row, i)? {
                    return Ok(false);
                }
            }
        }
        if self.keeps_left && !matched {
            clear(row, &self.join.right_slots);
            return hand_on(sink, row);
        }
        Ok(true)
    }

    /// Joins one row of a side with those that an index finds in the other one.
    fn look_up(&self, few: &ByIndex, row: &mut Row, sink: Emit) -> Result<bool> {
        check_query_canceled()?;
        let mut matched = false;
        let more = run_source(&few.scan, row, self.parent, self.env, &mut |row| {
            if !accepts(&few.on, row, self.parent, self.env)? {
                return Ok(true);
            }
            matched = true;
            hand_on(sink, row)
        })?;
        if more && self.keeps_left && !matched {
            clear(row, &self.join.right_slots);
            return hand_on(sink, row);
        }
        Ok(more)
    }

    /// Gives the rows of the table that have matched nothing.
    fn unmatched(&self, row: &mut Row, table: &HashTable, used: &[bool], sink: Emit) -> Result<bool> {
        if !self.keeps_right {
            return Ok(true);
        }
        clear(row, &self.join.left_slots);
        for (i, _) in used.iter().enumerate().filter(|(_, used)| !**used) {
            table.read(i, &self.join.right_slots, row)?;
            if !hand_on(sink, row)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn key_of(&self, row: &Row, is_right: bool, key: &mut Vec<u8>) -> Result<bool> {
        let exprs = self.join.keys.iter().map(|k| if is_right { &k.1 } else { &k.0 });
        join_key(exprs, &Scope::new(row, self.parent), self.env, key)
    }
}

impl ByIndex {
    /// If the partners of the few rows in this table are found by an index.
    pub(crate) fn is_for(&self, table: &HashTable) -> bool {
        self.is_left && table.is_whole() && table.len() <= self.most
    }
}

fn clear(row: &mut Row, slots: &[usize]) {
    slots.iter().for_each(|s| row[*s] = Value::Null);
}

pub(crate) fn right_side(join: &Join) -> Side<'_> {
    Side {
        source: &join.right,
        keys: join.keys.iter().map(|k| &k.1).collect(),
        slots: &join.right_slots,
        id: join.id,
        keeps_all: matches!(join.kind, JoinKind::Right | JoinKind::Full),
        // The keys of rows in files are found once more.
        may_divide: !join.keys.iter().any(|(left, right)| left.is_volatile() || right.is_volatile()),
    }
}

/// The table on the left side that gives the only key of a join, and the column.
fn only_key(join: &Join) -> Option<(&Scan, usize)> {
    let [(Expr::Column(slot), _)] = &join.keys[..] else { return None };
    let mut source = &join.left;
    loop {
        match source {
            Source::Scan(scan) => {
                let column = slot.checked_sub(scan.offset).filter(|c| *c < scan.table.columns.len())?;
                return Some((scan, column));
            }
            // Nothing there may lead to an error for a row that is left out.
            Source::Join(join)
                if !join.dependent
                    && join.kind == JoinKind::Inner
                    && join.few.is_none()
                    && join.on.is_none()
                    && join.keys.iter().all(|k| matches!(k.0, Expr::Column(_))) =>
            {
                source = &join.left
            }
            _ => return None,
        }
    }
}

pub(crate) fn run_join(join: &Join, row: &mut Row, parent: Option<&Scope>, env: &Env, sink: Emit) -> Result<bool> {
    let keeps_left = matches!(join.kind, JoinKind::Left | JoinKind::Full);
    let keeps_right = matches!(join.kind, JoinKind::Right | JoinKind::Full);
    let wanted = env.wanted.take();
    if join.dependent {
        return run_source(&join.left, row, parent, env, &mut |row| {
            check_query_canceled()?;
            let mut matched = false;
            let more = run_source(&join.right, row, parent, env, &mut |row| {
                if !accepts(&join.on, row, parent, env)? {
                    return Ok(true);
                }
                matched = true;
                hand_on(sink, row)
            })?;
            if more && keeps_left && !matched {
                clear(row, &join.right_slots);
                return hand_on(sink, row);
            }
            Ok(more)
        });
    }
    let joiner = Joiner { join, parent, env, keeps_left, keeps_right };
    let mut done = 0;
    if let Some(few) = join.few.as_ref().filter(|few| !few.is_left) {
        let mut most = env.lookups_left(join.id, few.most);
        if let Some(wanted) = wanted {
            // Some of the rows may have no partner.
            most = most.min(wanted.saturating_mul(2).max(100));
        }
        if most > 0 {
            if is_join(&join.left) {
                env.wanted.set(Some(most));
            }
            // Nothing else can be read while the left side gives its rows.
            let mut first = RowStore::new(env.memory);
            let is_all = run_source(&join.left, row, parent, env, &mut |row| {
                check_query_canceled()?;
                first.push(join.left_slots.iter().map(|s| &row[*s]))?;
                Ok(first.len() < most)
            })?;
            first.rest()?;
            env.count_lookups(join.id, first.len());
            let mut place = Place::default();
            while let Some(bytes) = first.next_bytes(&mut place)? {
                read_into(bytes, &join.left_slots, row)?;
                if !joiner.look_up(few, row, sink)? {
                    return Ok(false);
                }
            }
            if is_all {
                return Ok(true);
            }
            done = first.len();
        }
    }
    let table = build(&right_side(join), row.len(), parent, env)?;
    if table.len() == 0 && table.is_whole() && !keeps_left {
        return Ok(true);
    }
    if let Some(few) = join.few.as_ref().filter(|few| few.is_for(&table)) {
        for i in 0..table.len() {
            table.read(i, &join.right_slots, row)?;
            if !joiner.look_up(few, row, sink)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    let only_key = only_key(join).filter(|_| !keeps_left && done == 0 && table.is_whole() && env.profile.is_none());
    if let Some((scan, column)) = only_key {
        env.partners.borrow_mut().insert(key_of_step(scan), Partners::new(column, table.clone()));
    }
    let used_of = |table: &HashTable| vec![false; if keeps_right { table.len() } else { 0 }];
    let mut used = used_of(&table);
    let mut key = vec![];
    // The left rows that belong to the parts in files.
    let mut waiting: Vec<RowStore> = table.rest.iter().map(|_| RowStore::new(0)).collect();
    let more = run_source(&join.left, row, parent, env, &mut |row| {
        check_query_canceled()?;
        // These have been looked up.
        if done > 0 {
            done -= 1;
            return Ok(true);
        }
        let has_key = !join.keys.is_empty() && joiner.key_of(row, false, &mut key)?;
        if has_key && !waiting.is_empty() {
            let part = part_of(&key);
            if part > 0 {
                if keeps_left || !table.rest[part - 1].is_empty() {
                    waiting[part - 1].push(join.left_slots.iter().map(|s| &row[*s]))?;
                }
                return Ok(true);
            }
        }
        joiner.probe(row, has_key.then_some(&key[..]), &table, &mut used, sink)
    })?;
    // A join in between may have found that it needs no rows.
    if let Some((scan, _)) = only_key {
        env.partners.borrow_mut().remove(&key_of_step(scan));
    }
    if !more || !joiner.unmatched(row, &table, &used, sink)? {
        return Ok(false);
    }
    drop(used);
    waiting.iter_mut().try_for_each(RowStore::rest)?;
    for (right, left) in table.rest.iter().zip(waiting) {
        if left.is_empty() && !keeps_right {
            continue;
        }
        let (mut part, mut place) = (HashTable::default(), Place::default());
        while let Some(bytes) = right.next_bytes(&mut place)? {
            check_query_canceled()?;
            read_into(bytes, &join.right_slots, row)?;
            // Only rows with a key are in files.
            joiner.key_of(row, true, &mut key)?;
            part.bytes.extend_from_slice(bytes);
            part.added(Some(&key))?;
        }
        let mut used = used_of(&part);
        let mut place = Place::default();
        while let Some(bytes) = left.next_bytes(&mut place)? {
            check_query_canceled()?;
            read_into(bytes, &join.left_slots, row)?;
            joiner.key_of(row, false, &mut key)?;
            if !joiner.probe(row, Some(&key), &part, &mut used, sink)? {
                return Ok(false);
            }
        }
        if !joiner.unmatched(row, &part, &used, sink)? {
            return Ok(false);
        }
    }
    Ok(true)
}
