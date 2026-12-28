//! `FOR UPDATE` and its like: which tables of a query they lock.

use dovetail_common::{stack, DovetailError, Result};
use dovetail_sql::{JoinClause, JoinType, LockClause, SelectStmt, TableAlias, TableFactor};

use super::{error, Analyzer, Ctes, Frame};
use crate::plan::{LockedTable, Relation, Source};

fn is_meant(clause: &LockClause, name: &str) -> bool {
    clause.of.is_empty() || clause.of.iter().any(|of| of == name)
}

/// What the clause takes rows from, and if an outer join may fill them with NULLs.
fn factors<'a>(from: &'a TableFactor, joins: &'a [JoinClause]) -> Vec<(&'a TableFactor, bool)> {
    fn of<'a>(factor: &'a TableFactor) -> Vec<(&'a TableFactor, bool)> {
        if stack::is_low() {
            return stack::grow(|| of(factor));
        }
        match factor {
            TableFactor::Nested { from, joins, .. } => factors(from, joins),
            _ => vec![(factor, false)],
        }
    }
    let mut all = of(from);
    for join in joins {
        let mut right = of(&join.right);
        if matches!(join.join_type, JoinType::Right | JoinType::Full) {
            all.iter_mut().for_each(|n| n.1 = true);
        }
        if matches!(join.join_type, JoinType::Left | JoinType::Full) {
            right.iter_mut().for_each(|n| n.1 = true);
        }
        all.append(&mut right);
    }
    all
}

/// Lets the scan with its columns from `offset` also give the keys of its rows.
fn give_key(source: &mut Source, offset: usize, slot: usize) {
    if stack::is_low() {
        return stack::grow(|| give_key(source, offset, slot));
    }
    match source {
        Source::Scan(scan) if scan.offset == offset => scan.key_slot = Some(slot),
        Source::Join(join) => {
            give_key(&mut join.left, offset, slot);
            give_key(&mut join.right, offset, slot);
        }
        _ => {}
    }
}

impl Analyzer<'_> {
    /// The FROM clause with the locks in the subqueries and views that they are for.
    pub(super) fn handed_on(&self, stmt: &SelectStmt, ctes: &Ctes) -> Result<(Option<TableFactor>, Vec<JoinClause>)> {
        let (mut from, mut joins) = (stmt.from.clone(), stmt.joins.clone());
        for factor in from.iter_mut().chain(joins.iter_mut().map(|join| &mut join.right)) {
            self.hand_on(factor, &stmt.locks, ctes)?;
        }
        Ok((from, joins))
    }

    fn hand_on(&self, factor: &mut TableFactor, locks: &[LockClause], ctes: &Ctes) -> Result<()> {
        if stack::is_low() {
            return stack::grow(|| self.hand_on(factor, locks, ctes));
        }
        let effective = factor.effective_name().to_owned();
        let own = || locks.iter().filter(|clause| is_meant(clause, &effective));
        let Some(first) = own().next() else {
            if let TableFactor::Nested { from, joins, .. } = factor {
                self.hand_on(from, locks, ctes)?;
                joins.iter_mut().try_for_each(|join| self.hand_on(&mut join.right, locks, ctes))?;
            }
            return Ok(());
        };
        let refused = |what: &str| match first.of.is_empty() {
            true => Ok(()),
            false => error("0A000", format!("{} cannot be applied to a {what}", first.lock.sql())),
        };
        let inner = || own().map(|clause| LockClause { of: vec![], ..clause.clone() });
        match factor {
            factor if factor.is_json_table() => refused("table function")?,
            TableFactor::Subquery { query, .. } => query.locks.extend(inner()),
            TableFactor::Nested { from, joins, .. } => {
                self.hand_on(from, locks, ctes)?;
                joins.iter_mut().try_for_each(|join| self.hand_on(&mut join.right, locks, ctes))?;
            }
            TableFactor::Functions { .. } => refused("function")?,
            TableFactor::Table { name, .. } if ctes.iter().any(|c| c.name == *name) => refused("WITH query")?,
            TableFactor::Table { name, alias, .. } => {
                let Some(Relation::View { columns, query, .. }) = self.db.relation(name)? else { return Ok(()) };
                if !ctes.is_empty() {
                    // Its names must not stand for those of the WITH clause.
                    return Err(DovetailError::unsupported(format!("{} for a view next to a WITH clause", first.lock.sql())));
                }
                let mut query = (*query).clone();
                query.locks.extend(inner());
                let mut names = columns;
                names.iter_mut().zip(&alias.columns).for_each(|(name, given)| name.clone_from(given));
                let alias = TableAlias { name: Some(effective.clone()), columns: names };
                *factor = TableFactor::Subquery { query: Box::new(query), alias, lateral: false };
            }
        }
        Ok(())
    }

    /// The tables to be locked, with new slots for the keys of their rows. `from` is that of [`Self::handed_on`].
    pub(super) fn locked(
        &self, stmt: &SelectStmt, from: &(Option<TableFactor>, Vec<JoinClause>), source: &mut Source, frame: &Frame, ctes: &Ctes,
        width: &mut usize,
    ) -> Result<Vec<LockedTable>> {
        let factors = from.0.as_ref().map_or(vec![], |first| factors(first, &from.1));
        for clause in &stmt.locks {
            if let Some(name) = clause.of.iter().find(|of| factors.iter().all(|(f, _)| f.effective_name() != *of)) {
                return error("42P01", format!("relation \"{name}\" in {} clause not found in FROM clause", clause.lock.sql()));
            }
        }
        let mut tables = vec![];
        for (factor, is_nullable) in factors {
            let name = factor.effective_name();
            let clauses: Vec<_> = stmt.locks.iter().filter(|clause| is_meant(clause, name)).collect();
            let Some(lock) = clauses.iter().map(|clause| clause.lock).max() else { continue };
            let Some(wait) = clauses.iter().map(|clause| clause.wait).max() else { continue };
            if is_nullable {
                return error("0A000", format!("{} cannot be applied to the nullable side of an outer join", lock.sql()));
            }
            if !matches!(factor, TableFactor::Table { name, .. } if ctes.iter().all(|c| c.name != *name)) {
                continue;
            }
            // Never leave a table out without a word.
            let mut same = frame.rels.iter().filter(|r| r.name == name);
            let (Some((table, offset)), None) = (same.next().and_then(|r| r.table.clone()), same.next()) else {
                return Err(DovetailError::unsupported(format!("{} for the table \"{name}\" in this place", lock.sql())));
            };
            if table.is_materialized {
                return error("42809", format!("cannot lock rows in materialized view \"{}\"", super::write::short_name(&table.name)));
            }
            give_key(source, offset, *width);
            tables.push(LockedTable { table, slot: *width, lock, wait });
            *width += 1;
        }
        Ok(tables)
    }
}
