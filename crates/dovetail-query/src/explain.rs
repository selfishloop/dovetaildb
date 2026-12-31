//! Plans as a tree of steps with the names and words of PostgreSQL, as text or JSON.

use std::collections::HashMap;

use dovetail_common::{stack, SqlType, Value};
use dovetail_json::push_json_string;

use crate::analyze::write::{Change, Main, Work};
use crate::cast::{value_text, Names};
use crate::func::aggregate::{Aggregate, AGGREGATES, WINDOW_FUNCTIONS};
use crate::optimize::{estimate, estimate_plan};
use crate::plan::*;
use crate::profile::{key, Profile, Stat};

pub enum Field {
    Text(String),
    List(Vec<String>),
}

/// A step of a plan.
pub struct Node {
    /// `Hash Join` and so on.
    kind: &'static str,
    /// What follows the kind in the text, such as the name of a table.
    title: String,
    /// What only JSON has as fields because the title says it.
    details: Vec<(&'static str, String)>,
    fields: Vec<(&'static str, Field)>,
    /// How many rows are expected.
    rows: Option<f64>,
    /// The addresses of the steps that stand for this one, from the last to the first.
    keys: Vec<usize>,
    /// The steps before a filter that belongs to this one.
    unfiltered: Option<Vec<usize>>,
    children: Vec<Child>,
    /// Not part of the plan unless it has run.
    is_other_way: bool,
}

struct Child {
    relationship: &'static str,
    /// `SubPlan 1`
    name: Option<String>,
    node: Node,
}

pub struct Options {
    /// Show what is expected.
    pub costs: bool,
    pub verbose: bool,
}

fn node(kind: &'static str, key: usize) -> Node {
    Node {
        kind,
        title: String::new(),
        details: vec![],
        fields: vec![],
        rows: None,
        keys: vec![key],
        unfiltered: None,
        children: vec![],
        is_other_way: false,
    }
}

impl Node {
    fn with(mut self, relationship: &'static str, child: Node) -> Node {
        self.children.push(Child { relationship, name: None, node: child });
        self
    }

    fn list(&mut self, name: &'static str, items: Vec<String>) {
        if !items.is_empty() {
            self.fields.push((name, Field::List(items)));
        }
    }

    fn text(&mut self, name: &'static str, text: String) {
        self.fields.push((name, Field::Text(text)));
    }
}

/// The names of the values in the slots of a row.
type Slots = Vec<String>;

struct Explain<'a> {
    names: &'a dyn Names,
    /// The name of the primary key of a table.
    key_name: &'a dyn Fn(&Table) -> Option<String>,
    options: &'a Options,
    /// With several tables, columns are shown with the name of theirs.
    is_qualified: bool,
    scans: usize,
    /// The step computes the values itself that its expression uses.
    is_own: bool,
    /// The rows of the queries around, the next one last.
    outer: Vec<Slots>,
    subplans: usize,
    /// How many columns the recursions around have, by their numbers.
    recursions: Vec<(usize, usize)>,
    /// The columns of the queries of a WITH clause that are shown already, by their numbers.
    kept: HashMap<usize, Slots>,
    /// The steps of queries inside FROM whose names were needed before their place.
    made: HashMap<usize, Node>,
    /// The subqueries in the expressions of the step that is being built.
    found: Vec<Child>,
}

/// The steps of a statement. The first is that of the main part.
pub fn tree(work: &Work, names: &dyn Names, key_name: &dyn Fn(&Table) -> Option<String>, options: &Options) -> Node {
    let build = |is_qualified| {
        let mut explain = Explain { names, key_name, options, is_qualified, scans: 0, is_own: false, outer: vec![], subplans: 0, recursions: vec![], kept: HashMap::new(), made: HashMap::new(), found: vec![] };
        let mut root = match &work.main {
            Main::Select(query) => explain.plan(&query.plan).0,
            Main::Change(change) => explain.change(change),
        };
        for (_, change) in work.first.iter().chain(&work.last) {
            let node = explain.change(change);
            root.children.push(Child { relationship: "InitPlan", name: Some("CTE".into()), node });
        }
        (root, explain.scans)
    };
    match build(false) {
        (root, 0 | 1) => root,
        _ => build(true).0,
    }
}

fn short(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// A name as it must be written.
fn ident(name: &str) -> String {
    let is_plain = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_') && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if is_plain { name.to_owned() } else { format!("\"{}\"", name.replace('"', "\"\"")) }
}

/// An expression as part of a condition, where a call of an aggregate stands in parentheses.
fn grouped(name: &str) -> String {
    if name.contains('(') && !name.starts_with('(') { format!("({name})") } else { name.to_owned() }
}

fn numbered(count: usize) -> Slots {
    (1..=count).map(|i| format!("column{i}")).collect()
}

fn conjuncts(e: &Expr) -> Vec<&Expr> {
    match e {
        Expr::And(parts) => parts.iter().collect(),
        e => vec![e],
    }
}

fn all_of(parts: Vec<String>) -> Option<String> {
    match &parts[..] {
        [] => None,
        [one] => Some(one.clone()),
        _ => Some(format!("({})", parts.join(" AND "))),
    }
}

impl Explain<'_> {
    fn change(&mut self, change: &Change) -> Node {
        let mut own = node("ModifyTable", 0);
        let operation = match change {
            Change::Insert(_) => "Insert",
            Change::Update(_) => "Update",
            Change::Delete(_) => "Delete",
            Change::Merge(_) => "Merge",
        };
        let table = change.table();
        own.title = format!("{operation} on {}", self.relation(table));
        own.details = vec![("Operation", operation.into())];
        own.details.extend(self.table_details(table));
        // The address of the change may be that of its plan.
        own.keys = vec![key(change.table())];
        let (input, _) = self.plan(change.plan());
        own.with("Outer", input)
    }

    fn relation(&self, table: &Table) -> String {
        match (self.options.verbose, table.name.split_once('.')) {
            (true, None) => format!("public.{}", ident(&table.name)),
            (true, Some((schema, name))) => format!("{}.{}", ident(schema), ident(name)),
            _ => ident(short(&table.name)),
        }
    }

    fn table_details(&self, table: &Table) -> Vec<(&'static str, String)> {
        let name = short(&table.name).to_owned();
        let mut details = vec![("Relation Name", name.clone())];
        if self.options.verbose {
            details.push(("Schema", table.name.split_once('.').map_or("public", |n| n.0).into()));
        }
        details.push(("Alias", name));
        details
    }

    /// Puts the subqueries of its expressions below a step.
    fn finish(&mut self, mut own: Node, from: usize, output: Slots) -> (Node, Slots) {
        own.children.extend(self.found.drain(from..));
        (own, output)
    }

    fn plan(&mut self, plan: &Plan) -> (Node, Slots) {
        if stack::is_low() {
            return stack::grow(|| self.plan(plan));
        }
        let from = self.found.len();
        let expected = estimate_plan(plan);
        let (mut own, output) = match plan {
            Plan::Source { source, width } => {
                let mut slots = vec!["?".to_owned(); *width];
                self.fill(source, &mut slots);
                let own = self.source(source, &slots);
                (own, slots)
            }
            Plan::Project { input, exprs } => {
                let (mut own, slots) = self.plan(input);
                let output: Slots = exprs.iter().map(|e| self.show(e, &slots)).collect();
                if self.options.verbose && !own.fields.iter().any(|f| f.0 == "Output") {
                    own.fields.insert(0, ("Output", Field::List(output.clone())));
                }
                (own, output)
            }
            Plan::Truncate { input, width } => {
                let (own, mut slots) = self.plan(input);
                slots.truncate(*width);
                (own, slots)
            }
            Plan::Filter { input, condition } => {
                let (mut own, slots) = self.plan(input);
                self.is_own = own.kind == "Aggregate";
                let condition = self.show(condition, &slots);
                self.is_own = false;
                if own.fields.iter().any(|f| f.0 == "Filter") || matches!(own.kind, "Limit" | "Sort" | "WindowAgg" | "LockRows" | "Unique") {
                    own = node("Result", 0).with("Outer", own);
                    own.keys.clear();
                }
                own.unfiltered = Some(match own.keys.is_empty() {
                    true => own.children[0].node.keys.clone(),
                    false => own.keys.clone(),
                });
                own.text("Filter", condition);
                (own, slots)
            }
            Plan::Values(rows) if rows.len() == 1 => (node("Result", 0), rows[0].iter().map(|e| self.show(e, &[])).collect()),
            Plan::Values(rows) => {
                let mut own = node("Values Scan", 0);
                own.title = "\"*VALUES*\"".into();
                own.details = vec![("Alias", "*VALUES*".into())];
                (own, numbered(rows.first().map_or(0, Vec::len)))
            }
            Plan::ProjectSet { input, calls } => {
                let (below, mut slots) = self.plan(input);
                let more: Slots = calls.iter().map(|c| self.call(c.function.0.name, &c.args, &slots)).collect();
                slots.extend(more);
                (node("ProjectSet", 0).with("Outer", below), slots)
            }
            Plan::Aggregate(a) => {
                let (below, slots) = self.plan(&a.input);
                let mut own = node("Aggregate", 0);
                let strategy = if a.keys.is_empty() { "Plain" } else if a.sets.len() > 1 { "Mixed" } else { "Hashed" };
                own.details = vec![("Strategy", strategy.into())];
                let mut output: Slots = a.keys.iter().map(|e| self.show(e, &slots)).collect();
                let mut fields = vec![];
                match a.sets.len() {
                    0 | 1 => own.list("Group Key", output.clone()),
                    _ => {
                        for set in &a.sets {
                            let keys: Vec<_> = output.iter().zip(set).filter(|(_, on)| **on).map(|(k, _)| k.clone()).collect();
                            fields.push(format!("({})", keys.join(", ")));
                        }
                        own.list("Grouping Sets", fields);
                    }
                }
                output.extend(a.calls.iter().map(|call| self.aggregate(call, &slots)));
                output.push("grouping".into());
                (own.with("Outer", below), output)
            }
            Plan::Window { input, windows, calls } => {
                let (below, mut slots) = self.plan(input);
                let mut own = node("WindowAgg", 0);
                for (i, window) in windows.iter().enumerate() {
                    let mut parts = vec![];
                    if !window.partition.is_empty() {
                        let keys: Vec<_> = window.partition.iter().map(|e| self.show(e, &slots)).collect();
                        parts.push(format!("PARTITION BY {}", keys.join(", ")));
                    }
                    if !window.order.is_empty() {
                        parts.push(format!("ORDER BY {}", self.sort_keys(&window.order, &slots).join(", ")));
                    }
                    own.text("Window", format!("w{} AS ({})", i + 1, parts.join(" ")));
                }
                let more: Slots = calls.iter().map(|call| {
                    let args: Vec<_> = call.args.iter().map(|e| self.show(e, &slots)).collect();
                    let name = match &call.kind {
                        WindowKind::Function(f) => WINDOW_FUNCTIONS.iter().find(|w| w.3 == *f).map_or("?", |w| w.0),
                        WindowKind::Aggregate(a) => aggregate_name(*a),
                    };
                    let args = if name == "count" && args.is_empty() { "*".into() } else { args.join(", ") };
                    format!("{name}({args}) OVER w{}", call.window + 1)
                }).collect();
                slots.extend(more);
                (own.with("Outer", below), slots)
            }
            Plan::Sort { input, keys, limit } => {
                let (below, slots) = self.plan(input);
                let mut own = node("Sort", 0);
                let sort_keys = keys;
                let keys = self.sort_keys(keys, &slots);
                own.list("Sort Key", keys);
                if !limit.is_empty() {
                    own.text("Sort Method", "top-N heapsort".into());
                    if let Some(found) = crate::by_index::index_for(input, sort_keys) {
                        own.text("Index for Few Rows", found.scan.table.indexes[found.index].name.clone());
                    }
                }
                (own.with("Outer", below), slots)
            }
            Plan::Distinct(input, _) => {
                let (below, slots) = self.plan(input);
                let mut own = node("Aggregate", 0);
                own.details = vec![("Strategy", "Hashed".into())];
                own.list("Group Key", slots.clone());
                (own.with("Outer", below), slots)
            }
            Plan::DistinctOn { input, .. } => {
                let (below, slots) = self.plan(input);
                (node("Unique", 0).with("Outer", below), slots)
            }
            Plan::Limit { input, .. } => {
                let (below, slots) = self.plan(input);
                (node("Limit", 0).with("Outer", below), slots)
            }
            Plan::Lock { input, .. } => {
                let (below, slots) = self.plan(input);
                (node("LockRows", 0).with("Outer", below), slots)
            }
            Plan::SetOperation { kind: SetKind::Union, all, left, right, .. } => {
                let ((left, slots), (right, _)) = (self.plan(left), self.plan(right));
                let mut own = if *all { node("Append", 0) } else { node("Aggregate", 0) };
                if !*all {
                    own.details = vec![("Strategy", "Hashed".into())];
                    own.list("Group Key", slots.clone());
                }
                (own.with("Member", left).with("Member", right), slots)
            }
            Plan::SetOperation { kind, all, left, right, .. } => {
                let ((left, slots), (right, _)) = (self.plan(left), self.plan(right));
                let mut own = node("SetOp", 0);
                let command = format!("{kind:?}{}", if *all { " All" } else { "" });
                own.title = command.clone();
                own.details = vec![("Strategy", "Hashed".into()), ("Command", command)];
                (own.with("Outer", left).with("Inner", right), slots)
            }
            Plan::Cte { plan, cached: false, .. } => self.plan(plan),
            Plan::Cte { id, plan, .. } => {
                // The steps stand where the rows are used first.
                if let Some(slots) = self.kept.get(id) {
                    return (node("CTE Scan", 0), slots.clone());
                }
                let (below, slots) = self.plan(plan);
                self.kept.insert(*id, slots.clone());
                (node("CTE Scan", 0).with("Subquery", below), slots)
            }
            Plan::Recursive { id, base, step, .. } => {
                let (base, slots) = self.plan(base);
                self.recursions.push((*id, slots.len()));
                let (step, _) = self.plan(step);
                self.recursions.pop();
                // The rows of the steps are not those of the base.
                let slots = numbered(slots.len());
                (node("Recursive Union", 0).with("Outer", base).with("Inner", step), slots)
            }
            Plan::Working { id } => {
                let width = self.recursions.iter().rev().find(|r| r.0 == *id).map_or(0, |r| r.1);
                (node("WorkTable Scan", 0), numbered(width))
            }
            Plan::Changed { .. } => (node("CTE Scan", 0), vec![]),
        };
        own.keys.retain(|k| *k != 0);
        own.keys.insert(0, key(plan));
        own.rows = Some(expected);
        self.finish(own, from, output)
    }

    fn sort_keys(&mut self, keys: &[SortKey], slots: &[String]) -> Vec<String> {
        let one = |k: &SortKey| {
            let nulls = match (k.descending, k.nulls_first) {
                (false, true) => " NULLS FIRST",
                (true, false) => " NULLS LAST",
                _ => "",
            };
            format!("{}{}{nulls}", grouped(&self.show(&k.expr, slots)), if k.descending { " DESC" } else { "" })
        };
        keys.iter().map(one).collect()
    }

    /// The names of all slots that a source fills.
    fn fill(&mut self, source: &Source, slots: &mut Slots) {
        if stack::is_low() {
            return stack::grow(|| self.fill(source, slots));
        }
        let mut set = |at: usize, name: String| {
            if at >= slots.len() {
                slots.resize(at + 1, "?".into());
            }
            slots[at] = name;
        };
        match source {
            Source::Nothing => {}
            Source::Scan(scan) => {
                for (i, column) in scan.table.columns.iter().enumerate() {
                    let name = ident(&column.name);
                    set(scan.offset + i, if self.is_qualified { format!("{}.{name}", ident(short(&scan.table.name))) } else { name });
                }
                scan.key_slot.into_iter().for_each(|slot| set(slot, "ctid".into()));
            }
            Source::Query { plan, offset, width, .. } => {
                self.outer.push(slots.clone());
                let (node, names) = self.plan(plan);
                self.outer.pop();
                // Making it again for `source` would take twice as long for every level.
                self.made.insert(key(&**plan), node);
                for (i, name) in names.into_iter().take(*width).enumerate() {
                    if offset + i < slots.len() {
                        slots[offset + i] = name;
                    }
                }
            }
            Source::Functions { calls, ordinality, offset, .. } => {
                let mut at = *offset;
                for (name, _) in calls.iter().flat_map(|c| &c.columns) {
                    set(at, ident(name));
                    at += 1;
                }
                if *ordinality {
                    set(at, "ordinality".into());
                }
            }
            Source::Join(join) => {
                self.fill(&join.left, slots);
                self.fill(&join.right, slots);
            }
            Source::Filter { source, .. } | Source::Lookup { source, .. } => self.fill(source, slots),
        }
    }

    fn filter(&mut self, own: &mut Node, name: &'static str, filter: &Option<Expr>, known: &[String], slots: &[String]) {
        let Some(filter) = filter else { return };
        let parts: Vec<String> = conjuncts(filter).into_iter().map(|e| self.show(e, slots)).filter(|part| !known.contains(part)).collect();
        if let Some(text) = all_of(parts) {
            own.text(name, text);
        }
    }

    fn source(&mut self, source: &Source, slots: &Slots) -> Node {
        if stack::is_low() {
            return stack::grow(|| self.source(source, slots));
        }
        let from = self.found.len();
        let mut own = match source {
            Source::Nothing => node("Result", 0),
            Source::Scan(scan) => {
                let mut own = self.scan(scan, slots);
                own.keys = vec![key(&**scan)];
                own
            }
            Source::Query { plan, filter, .. } => {
                let below = match self.made.remove(&key(&**plan)) {
                    Some(node) => node,
                    None => {
                        self.outer.push(slots.clone());
                        let (node, _) = self.plan(plan);
                        self.outer.pop();
                        node
                    }
                };
                let mut own = node("Subquery Scan", 0);
                self.filter(&mut own, "Filter", filter, &[], slots);
                own.unfiltered = filter.as_ref().map(|_| below.keys.clone());
                own.with("Subquery", below)
            }
            Source::Functions { calls, filter, .. } => {
                let mut own = node("Function Scan", 0);
                let names: Vec<_> = calls.iter().map(|c| c.function.0.name.trim_start_matches('_')).collect();
                own.title = names.join(", ");
                own.details = vec![("Function Name", own.title.clone())];
                if self.options.verbose {
                    let calls = calls.iter().map(|c| self.call(c.function.0.name, &c.args, slots)).collect::<Vec<_>>();
                    own.text("Function Call", calls.join(", "));
                }
                self.filter(&mut own, "Filter", filter, &[], slots);
                own
            }
            Source::Filter { source, condition } => {
                let mut below = self.source(source, slots);
                let condition = Some(condition.clone());
                if below.fields.iter().any(|f| f.0 == "Filter") {
                    let mut own = node("Result", 0);
                    self.filter(&mut own, "Filter", &condition, &[], slots);
                    own.unfiltered = Some(below.keys.clone());
                    own.with("Outer", below)
                } else {
                    below.unfiltered = Some(below.keys.clone());
                    self.filter(&mut below, "Filter", &condition, &[], slots);
                    below
                }
            }
            Source::Lookup { source, direct, keys, probes, filter, .. } => {
                let mut own = node("Hash Lookup", 0);
                let parts: Vec<_> = keys.iter().zip(probes).map(|(k, p)| format!("({} = {})", self.show(k, slots), self.show(p, slots))).collect();
                own.text("Hash Cond", all_of(parts.clone()).unwrap_or_default());
                self.filter(&mut own, "Filter", filter, &parts, slots);
                let mut below = self.source(source, slots);
                if let Some((scan, limit)) = direct {
                    let scan = self.source(scan, slots);
                    own.text("Index Alternative", match limit {
                        1 => format!("if the other rows lead to an error: {}", scan.heading()),
                        _ => format!("for the first {limit} rows instead: {}", scan.heading()),
                    });
                    below.is_other_way = true;
                    own = own.with("Outer", scan);
                }
                own.with("Inner", below)
            }
            Source::Join(join) => {
                let kind = if join.keys.is_empty() { "Nested Loop" } else { "Hash Join" };
                let mut own = node(kind, 0);
                own.details = vec![("Join Type", format!("{:?}", join.kind))];
                let parts: Vec<_> = join.keys.iter().map(|(l, r)| format!("({} = {})", self.show(l, slots), self.show(r, slots))).collect();
                if let Some(condition) = all_of(parts.clone()) {
                    own.text("Hash Cond", condition);
                }
                let turned = join.keys.iter().map(|(l, r)| format!("({} = {})", self.show(r, slots), self.show(l, slots)));
                let known: Vec<_> = parts.into_iter().chain(turned.collect::<Vec<_>>()).collect();
                self.filter(&mut own, "Join Filter", &join.on, &known, slots);
                let (left, right) = (self.source(&join.left, slots), self.source(&join.right, slots));
                own = own.with("Outer", left).with("Inner", right);
                if let Some(few) = &join.few {
                    let mut scan = self.source(&few.scan, slots);
                    own.text("Index Alternative", format!("for at most {} rows instead: {}", few.most, scan.heading()));
                    scan.is_other_way = true;
                    own = own.with("Inner", scan);
                }
                own
            }
        };
        own.keys.retain(|k| *k != 0);
        own.keys.insert(0, key(source));
        own.rows = Some(estimate(source));
        self.finish(own, from, vec![]).0
    }

    fn scan(&mut self, scan: &Scan, slots: &Slots) -> Node {
        self.scans += 1;
        let table = &scan.table;
        let relation = self.relation(table);
        let column = |at: usize, this: &mut Self| match at.checked_sub(EXPRESSION) {
            Some(i) => {
                let e = table.expressions[i].0.clone().moved(scan.offset);
                this.show(&e, slots)
            }
            None => slots.get(scan.offset + at).cloned().unwrap_or_default(),
        };
        let mut parts = vec![];
        let mut range = |this: &mut Self, name: &str, low: &Limit<Expr>, high: &Limit<Expr>| {
            for (limit, op) in [(low, ">"), (high, "<")] {
                if let Some((e, inclusive)) = limit {
                    parts.push(format!("({name} {op}{} {})", if *inclusive { "=" } else { "" }, this.show(e, slots)));
                }
            }
        };
        let any = |values: &[Expr], this: &mut Self| {
            let all: Vec<_> = values.iter().map(|e| this.show(e, slots)).collect();
            format!("ANY (ARRAY[{}])", all.join(", "))
        };
        let own_key = table.key.map_or_else(|| "ctid".to_owned(), |at| column(at, self));
        let index = match &scan.access {
            Access::All => None,
            Access::Keys(_) | Access::KeyArray(_) | Access::KeyRange { .. } => {
                Some(((self.key_name)(table).unwrap_or_else(|| format!("{}_pkey", short(&table.name))), &IndexKind::BTree))
            }
            Access::Index { index, .. }
            | Access::IndexKeys { index, .. }
            | Access::IndexArray { index, .. }
            | Access::Contains { index, .. }
            | Access::HasKeys { index, .. }
            | Access::Search { index, .. } => Some((short(&table.indexes[*index].name).to_owned(), &table.indexes[*index].kind)),
        };
        match &scan.access {
            Access::All => {}
            Access::Keys(keys) if keys.len() == 1 => parts.push(format!("({own_key} = {})", self.show(&keys[0], slots))),
            Access::Keys(keys) => parts.push(format!("({own_key} = {})", any(keys, self))),
            Access::KeyArray(e) => parts.push(format!("({own_key} = ANY ({}))", self.show(e, slots))),
            Access::KeyRange { low, high } => range(self, &own_key, low, high),
            Access::Index { index, equal, low, high } => {
                let columns = &table.indexes[*index].columns;
                let mut found: Vec<_> = equal.iter().zip(columns).map(|(e, at)| format!("({} = {})", column(*at, self), self.show(e, slots))).collect();
                if let Some(at) = columns.get(equal.len()) {
                    let name = column(*at, self);
                    range(self, &name, low, high);
                }
                found.append(&mut parts);
                parts = found;
            }
            Access::IndexKeys { index, values } => {
                let name = column(table.indexes[*index].columns[0], self);
                parts.push(format!("({name} = {})", any(values, self)));
            }
            Access::IndexArray { index, array } => {
                let name = column(table.indexes[*index].columns[0], self);
                parts.push(format!("({name} = ANY ({}))", self.show(array, slots)));
            }
            Access::Contains { index, value } => {
                parts.push(format!("({} @> {})", column(table.indexes[*index].columns[0], self), self.show(value, slots)));
            }
            Access::HasKeys { index, keys, all } => {
                let name = column(table.indexes[*index].columns[0], self);
                parts.push(format!("({name} {} {})", if *all { "?&" } else { "?|" }, self.show(keys, slots)));
            }
            Access::Search { index, query } => {
                parts.push(format!("({} @@ {})", column(table.indexes[*index].columns[0], self), self.show(query, slots)));
            }
        }
        let is_back = scan.order.is_some_and(|order| order.descending);
        let mut own = match index {
            None => {
                let mut own = node("Seq Scan", 0);
                own.title = relation;
                own
            }
            Some((name, kind)) => {
                let mut own = node("Index Scan", 0);
                own.title = format!("{}using {} on {relation}", if is_back { "Backward " } else { "" }, ident(&name));
                own.details = vec![("Scan Direction", if is_back { "Backward" } else { "Forward" }.into()), ("Index Name", name)];
                match kind {
                    IndexKind::BTree | IndexKind::JsonPath(_) => {}
                    IndexKind::Gin => own.text("Index Method", "GIN".into()),
                    IndexKind::FullText => own.text("Index Method", "FTS".into()),
                }
                own
            }
        };
        own.details.extend(self.table_details(table));
        if let Some(condition) = all_of(parts.clone()) {
            own.text("Index Cond", condition);
        }
        self.filter(&mut own, "Filter", &scan.filter, &parts, slots);
        own
    }

    fn aggregate(&mut self, call: &AggregateCall, slots: &[String]) -> String {
        let args: Vec<_> = call.args.iter().map(|e| self.show(e, slots)).collect();
        let mut text = format!("{}(", aggregate_name(call.kind));
        text += if call.distinct { "DISTINCT " } else { "" };
        text += &if call.kind == Aggregate::CountAll { "*".into() } else { args.join(", ") };
        if !call.order.is_empty() {
            text += &format!(" ORDER BY {}", self.sort_keys(&call.order, slots).join(", "));
        }
        text += ")";
        if let Some(filter) = &call.filter {
            text += &format!(" FILTER (WHERE {})", self.show(filter, slots));
        }
        text
    }

    fn call(&mut self, name: &str, args: &[Expr], slots: &[String]) -> String {
        let args: Vec<_> = args.iter().map(|e| self.show(e, slots)).collect();
        match &args[..] {
            [a, b] if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') => format!("({a} {name} {b})"),
            [a] if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') => format!("({name} {a})"),
            args => format!("{}({})", name.trim_start_matches('_'), args.join(", ")),
        }
    }

    fn value(&self, value: &Value, ty: Option<&SqlType>) -> String {
        let quoted = |s: String| format!("'{}'", s.replace('\'', "''"));
        let guessed = match value {
            Value::Null => return "NULL".into(),
            Value::Bool(b) => return b.to_string(),
            Value::Int64(n) if ty.is_none_or(|ty| ty.is_integer()) => return if *n < 0 { format!("'{n}'::{}", ty.unwrap_or(&SqlType::Int4)) } else { n.to_string() },
            Value::Int64(_) => SqlType::Int8,
            Value::Float64(_) => SqlType::Float8,
            Value::Decimal(_) => SqlType::Numeric(None),
            Value::Text(_) => SqlType::Text,
            Value::Date(_) => SqlType::Date,
            Value::Time(_) => SqlType::Time(None),
            Value::Timestamp(_) => SqlType::Timestamp(None),
            Value::TimestampTz(_) => SqlType::TimestampTz(None),
            Value::Interval(_) => SqlType::Interval,
            Value::Uuid(_) => SqlType::Uuid,
            Value::Blob(_) => SqlType::Bytea,
            Value::Jsonb(_) => SqlType::Jsonb,
            // Its items can only be read with their type.
            Value::Array(_) if ty.is_none() => return "'{..}'".into(),
            Value::Array(_) => SqlType::Text,
        };
        let ty = ty.unwrap_or(&guessed);
        let text = quoted(value_text(value, ty, self.names));
        if matches!(value, Value::Decimal(_)) && ty.is_number() { format!("{text}::numeric") } else { format!("{text}::{ty}") }
    }

    fn show(&mut self, e: &Expr, slots: &[String]) -> String {
        if stack::is_low() {
            return stack::grow(|| self.show(e, slots));
        }
        let join = |this: &mut Self, items: &[Expr], by: &str| items.iter().map(|e| this.show(e, slots)).collect::<Vec<_>>().join(by);
        match e {
            Expr::Const(value) => self.value(value, None),
            Expr::Column(i) if self.is_own => slots.get(*i).cloned().unwrap_or_else(|| "?".into()),
            Expr::Column(i) => slots.get(*i).map_or_else(|| "?".into(), |name| grouped(name)),
            Expr::Outer { level, index } => {
                let row = self.outer.len().checked_sub(*level).and_then(|at| self.outer.get(at));
                row.and_then(|row| row.get(*index)).map_or_else(|| "?".into(), |name| grouped(name))
            }
            Expr::Param(i) => format!("${}", i + 1),
            Expr::Call(call) => {
                let args: Vec<String> = call.args.iter().zip(&call.types).map(|(e, ty)| match e {
                    Expr::Const(value) => self.value(value, Some(ty)),
                    e => self.show(e, slots),
                }).collect();
                let name = call.function.0.name;
                let is_word = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
                match &args[..] {
                    [a, b] if !is_word => format!("({a} {name} {b})"),
                    [a] if !is_word => format!("({name} {a})"),
                    args => format!("{}({})", name.trim_start_matches('_'), args.join(", ")),
                }
            }
            Expr::Cast { expr, to, .. } => {
                let inner = self.show(expr, slots);
                if inner.starts_with('(') || inner.starts_with('$') { format!("{inner}::{to}") } else { format!("({inner})::{to}") }
            }
            Expr::Compare { op, left, right } => {
                let op = match op {
                    CompareOp::Eq => "=",
                    CompareOp::Ne => "<>",
                    CompareOp::Lt => "<",
                    CompareOp::Le => "<=",
                    CompareOp::Gt => ">",
                    CompareOp::Ge => ">=",
                };
                format!("({} {op} {})", self.show(left, slots), self.show(right, slots))
            }
            Expr::And(items) => format!("({})", join(self, items, " AND ")),
            Expr::Or(items) => format!("({})", join(self, items, " OR ")),
            Expr::Not(e) => format!("(NOT {})", self.show(e, slots)),
            Expr::IsNull { expr, negated } => format!("({} IS {}NULL)", self.show(expr, slots), if *negated { "NOT " } else { "" }),
            Expr::IsBool { expr, value, negated } => {
                let value = value.map_or("UNKNOWN", |v| if v { "TRUE" } else { "FALSE" });
                format!("({} IS {}{value})", self.show(expr, slots), if *negated { "NOT " } else { "" })
            }
            Expr::Distinct { left, right, negated } => {
                format!("({} IS {}DISTINCT FROM {})", self.show(left, slots), if *negated { "NOT " } else { "" }, self.show(right, slots))
            }
            Expr::InList { expr, items, .. } => format!("({} = ANY (ARRAY[{}]))", self.show(expr, slots), join(self, items, ", ")),
            Expr::InArray { expr, array, item, .. } => {
                let array = self.array(array, item, slots);
                format!("({} = ANY ({array}))", self.show(expr, slots))
            }
            Expr::Quantified { left, array, item, test, all } => {
                let left = self.show(left, slots);
                let array = format!("{} ({})", if *all { "ALL" } else { "ANY" }, self.array(array, item, slots));
                self.within(slots, |this| this.show(test, &[left, array]))
            }
            Expr::Let { value, body } => {
                let mut value = self.show(value, slots);
                // It is shown at each place that uses it, which doubles the text with each level.
                if value.len() > 1000 {
                    value = "(...)".into();
                }
                self.within(slots, |this| this.show(body, &[value]))
            }
            Expr::Case { whens, otherwise } => {
                let whens: Vec<_> = whens.iter().map(|(when, then)| format!("WHEN {} THEN {}", self.show(when, slots), self.show(then, slots))).collect();
                format!("CASE {} ELSE {} END", whens.join(" "), self.show(otherwise, slots))
            }
            Expr::Coalesce(items) => format!("COALESCE({})", join(self, items, ", ")),
            Expr::Extreme { items, greatest, .. } => format!("{}({})", if *greatest { "GREATEST" } else { "LEAST" }, join(self, items, ", ")),
            Expr::Array { items, .. } => format!("ARRAY[{}]", join(self, items, ", ")),
            Expr::Record { items, .. } => format!("ROW({})", join(self, items, ", ")),
            Expr::Subscript { array, indexes, .. } => {
                let array = self.show(array, slots);
                indexes.iter().fold(array, |text, e| format!("{text}[{}]", self.show(e, slots)))
            }
            Expr::Slice { array, bounds, .. } => {
                let mut text = self.show(array, slots);
                for (low, high) in bounds {
                    let mut limit = |e: &Option<Expr>| e.as_ref().map_or_else(String::new, |e| self.show(e, slots));
                    let (low, high) = (limit(low), limit(high));
                    text += &format!("[{low}:{high}]");
                }
                text
            }
            Expr::Subquery(q) => {
                self.subplans += 1;
                let relationship = if q.outer.is_empty() && q.cached { "InitPlan" } else { "SubPlan" };
                let name = format!("{relationship} {}", self.subplans);
                let left = match &q.kind {
                    SubqueryKind::In(left) => Some(join(self, left, ", ")),
                    _ => None,
                };
                let (node, _) = self.within(slots, |this| this.plan(&q.plan));
                self.found.push(Child { relationship, name: Some(name.clone()), node });
                match (&q.kind, left) {
                    (SubqueryKind::Exists, _) => format!("EXISTS({name})"),
                    (SubqueryKind::Array { .. }, _) => format!("ARRAY({name})"),
                    (_, Some(left)) => format!("(ANY ({left} = ({name}).col1))"),
                    (SubqueryKind::Quantified { all, .. }, _) => format!("({} {name})", if *all { "ALL" } else { "ANY" }),
                    _ => format!("({name})"),
                }
            }
            Expr::JsonSearch(search) => {
                let name = match search.kind {
                    SearchKind::Exists => "JSON_EXISTS",
                    SearchKind::Value => "JSON_VALUE",
                    SearchKind::Query { .. } => "JSON_QUERY",
                };
                let [document, path, _] = &search.args;
                let returning = if search.kind == SearchKind::Exists { String::new() } else { format!(" RETURNING {}", search.ty) };
                format!("{name}({}, {}{returning})", self.show(document, slots), self.show(path, slots))
            }
            Expr::Grouping { .. } => "GROUPING(..)".into(),
            Expr::AggregateRef(_) | Expr::WindowRef(_) | Expr::SetRef(_) => "?".into(),
        }
    }

    fn array(&mut self, e: &Expr, item: &SqlType, slots: &[String]) -> String {
        match e {
            Expr::Const(value) => self.value(value, Some(&SqlType::Array(Box::new(item.clone())))),
            e => self.show(e, slots),
        }
    }

    /// Something that sees the present row as one of those around.
    fn within<T>(&mut self, slots: &[String], f: impl FnOnce(&mut Self) -> T) -> T {
        self.outer.push(slots.to_vec());
        let result = f(self);
        self.outer.pop();
        result
    }
}

fn aggregate_name(kind: Aggregate) -> &'static str {
    AGGREGATES.iter().find(|a| a.3 == kind).map_or("?", |a| a.0)
}

// ---------------------------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------------------------

impl Profile {
    fn stat(&self, node: &Node) -> Option<Stat> {
        node.keys.iter().find_map(|k| self.of(*k))
    }

    /// How many rows the filter of a step has left out in one loop.
    fn removed_by(&self, node: &Node) -> Option<f64> {
        let own = self.stat(node)?;
        let by_itself = node.keys.iter().filter_map(|k| self.of(*k));
        if by_itself.clone().any(|s| s.is_uncounted) {
            return None;
        }
        let before = node.unfiltered.as_ref().and_then(|keys| keys.iter().find_map(|k| self.of(*k)));
        let removed = by_itself.map(|s| s.removed).sum::<u64>() + before.map_or(0, |s| s.rows.saturating_sub(own.rows));
        Some(removed as f64 / own.loops.max(1) as f64)
    }

    fn is_shown(&self, node: &Node) -> bool {
        !node.is_other_way || self.stat(node).is_some()
    }
}

fn millis(time: std::time::Duration, loops: u64) -> f64 {
    time.as_secs_f64() * 1000.0 / loops.max(1) as f64
}

fn is_shown(child: &Child, measured: Option<&Profile>) -> bool {
    match measured {
        Some(measured) => measured.is_shown(&child.node),
        None => !child.node.is_other_way,
    }
}

impl Node {
    /// The kind and the title as one line.
    fn heading(&self) -> String {
        let detail = |name: &str| self.details.iter().find(|d| d.0 == name).map(|d| d.1.as_str());
        let name = match (self.kind, detail("Strategy")) {
            ("ModifyTable", _) => return self.title.clone(),
            ("Aggregate", Some("Hashed")) => "HashAggregate",
            ("Aggregate", Some("Mixed")) => "MixedAggregate",
            ("SetOp", _) => "HashSetOp",
            ("Seq Scan", _) => return format!("Seq Scan on {}", self.title),
            ("Function Scan" | "Values Scan", _) => return format!("{} on {}", self.kind, self.title),
            ("Hash Join", _) => return match detail("Join Type") {
                Some(kind) if kind != "Inner" => format!("Hash {kind} Join"),
                _ => "Hash Join".into(),
            },
            ("Nested Loop", _) => return match detail("Join Type") {
                Some(kind) if kind != "Inner" => format!("Nested Loop {kind} Join"),
                _ => "Nested Loop".into(),
            },
            (kind, _) => kind,
        };
        if self.title.is_empty() { name.into() } else { format!("{name} {}", self.title) }
    }

    pub fn lines(&self, options: &Options, measured: Option<&Profile>) -> Vec<String> {
        let mut out = vec![];
        self.add_lines(0, options, measured, &mut out);
        out
    }

    fn add_lines(&self, indent: usize, options: &Options, measured: Option<&Profile>, out: &mut Vec<String>) {
        if stack::is_low() {
            return stack::grow(|| self.add_lines(indent, options, measured, out));
        }
        let mut line = self.heading();
        if let (true, Some(rows)) = (options.costs, self.rows) {
            line += &format!("  (rows={})", rows.round());
        }
        if let Some(measured) = measured {
            line += " ";
            line += &match measured.stat(self) {
                None => "(never executed)".to_owned(),
                Some(stat) => {
                    let time = match measured.has_times {
                        true => format!("time={:.3}..{:.3} ", millis(stat.first, stat.loops), millis(stat.total, stat.loops)),
                        false => String::new(),
                    };
                    format!("(actual {time}rows={:.2} loops={})", stat.rows as f64 / stat.loops.max(1) as f64, stat.loops)
                }
            };
        }
        let start = if indent == 0 { String::new() } else { " ".repeat(indent - 4) + "->  " };
        out.push(start + &line);
        let field = " ".repeat(indent + 2);
        for (name, value) in &self.fields {
            if *name == "Sort Method" && measured.is_none() {
                continue;
            }
            match value {
                Field::Text(s) => out.push(format!("{field}{name}: {s}")),
                Field::List(all) if *name == "Grouping Sets" => all.iter().for_each(|set| out.push(format!("{field}Group Key: {set}"))),
                Field::List(all) => out.push(format!("{field}{name}: {}", all.join(", "))),
            }
            if matches!(*name, "Filter" | "Join Filter") {
                if let Some(removed) = measured.and_then(|m| m.removed_by(self)).filter(|n| *n > 0.0 && *name == "Filter") {
                    out.push(format!("{field}Rows Removed by Filter: {}", removed.round()));
                }
            }
        }
        for child in self.children.iter().filter(|c| is_shown(c, measured)) {
            let mut indent = indent + 6;
            if let Some(name) = &child.name {
                out.push(format!("{field}{name}"));
                indent += 2;
            }
            child.node.add_lines(indent, options, measured, out);
        }
    }

    /// The object with `"Node Type"` and so on. `depth` is how far it stands to the right.
    pub fn json(&self, options: &Options, measured: Option<&Profile>, depth: usize, out: &mut String) {
        self.json_of(None, options, measured, depth, out);
    }

    fn json_of(&self, of: Option<&Child>, options: &Options, measured: Option<&Profile>, depth: usize, out: &mut String) {
        if stack::is_low() {
            return stack::grow(|| self.json_of(of, options, measured, depth, out));
        }
        let line = format!("\n{}", "  ".repeat(depth + 1));
        let text = |s: &str| {
            let mut out = String::new();
            push_json_string(s, &mut out);
            out
        };
        let mut fields: Vec<(&str, String)> = vec![("Node Type", text(self.kind))];
        fields.extend(self.details.iter().map(|(name, value)| (*name, text(value))));
        if let Some(child) = of {
            fields.push(("Parent Relationship", text(child.relationship)));
            fields.extend(child.name.iter().map(|name| ("Subplan Name", text(name))));
        }
        fields.push(("Parallel Aware", "false".into()));
        if let (true, Some(rows)) = (options.costs, self.rows) {
            fields.push(("Plan Rows", rows.round().to_string()));
        }
        if let Some(measured) = measured {
            let stat = measured.stat(self).unwrap_or_default();
            if measured.has_times {
                fields.push(("Actual Startup Time", format!("{:.3}", millis(stat.first, stat.loops))));
                fields.push(("Actual Total Time", format!("{:.3}", millis(stat.total, stat.loops))));
            }
            fields.push(("Actual Rows", format!("{:.2}", stat.rows as f64 / stat.loops.max(1) as f64)));
            fields.push(("Actual Loops", stat.loops.to_string()));
        }
        for (name, value) in &self.fields {
            if *name == "Sort Method" && measured.is_none() {
                continue;
            }
            fields.push((name, match value {
                Field::Text(s) => text(s),
                Field::List(all) => format!("[{}]", all.iter().map(|s| text(s)).collect::<Vec<_>>().join(", ")),
            }));
            if *name == "Filter" {
                fields.extend(measured.and_then(|m| m.removed_by(self)).map(|n| ("Rows Removed by Filter", n.round().to_string())));
            }
        }
        out.push('{');
        for (i, (name, value)) in fields.iter().enumerate() {
            *out += &format!("{}{line}\"{name}\": {value}", if i > 0 { "," } else { "" });
        }
        let mut is_first = true;
        for child in self.children.iter().filter(|c| is_shown(c, measured)) {
            *out += &if is_first { format!(",{line}\"Plans\": [{line}  ") } else { format!(",{line}  ") };
            is_first = false;
            child.node.json_of(Some(child), options, measured, depth + 2, out);
        }
        if !is_first {
            *out += &format!("{line}]");
        }
        *out += &format!("\n{}}}", "  ".repeat(depth));
    }
}
