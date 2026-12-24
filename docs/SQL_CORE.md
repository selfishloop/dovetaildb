# SQL core

How a statement is executed, and why it is built this way. The reference for results is PostgreSQL 18;
`crates/dovetail-pgwire/tests/sql_conformance.rs` compares about 2700 cases with its recorded answers.

## Stages

1. **Parser** (`dovetail-sql`): text to syntax tree. It decides nothing about names or types. What is not
   supported is an error, never skipped.
2. **Analyzer** (`crates/dovetail-query/src/`): syntax tree to plan. Every column reference becomes a position and
   every expression gets a type (`SqlType`) before a row is read. Quoted literals and parameters take their
   type from the context, implicit casts become explicit nodes, `ORDER BY` and `GROUP BY` refer to
   expressions and never to names of output columns. Errors about names and types are found here.
3. **Executor**: runs the plan. Rows are pushed from node to node, so `LIMIT` stops the scan. There is one
   implementation for each operation.
4. **Shortcuts**: special code for common simple statements. A shortcut may only be taken for a statement
   whose plan proves that it gives the same result, and tests run the same statements with shortcuts
   disabled (`DOVETAIL_NO_SHORTCUTS=1`) and compare.

`INSERT`, `UPDATE` and `DELETE` compute and check their rows in one place, inside and outside transactions.

## Rules

- The right answer or a clear error with PostgreSQL's SQLSTATE, never a silent wrong result.
- Two values are equal in `=`, `IN`, joins, `GROUP BY`, `DISTINCT` and unique indexes in the same cases.
- Integer arithmetic that overflows is an error.
- Result types are known before execution; `Describe` and the rows use the same ones.
- User input never ends the process: nesting is limited, no `unwrap` on values from a statement.

## Transactions and locks

The levels are those of PostgreSQL, and `READ COMMITTED` is the default for SQL. The typed `Transaction`
API keeps one snapshot (`REPEATABLE READ`).

| Level | Snapshot | Somebody else has changed the row |
|---|---|---|
| `READ COMMITTED` | new for every statement | waits, then runs the statement again with a new snapshot |
| `REPEATABLE READ` | from the first statement | waits, then `40001` unless the other one has rolled back |
| `SERIALIZABLE` | from the first statement | as above, and `40001` at COMMIT if a table that it has read was changed |

* Waiting ends with `55P03` after `lock_timeout` (or the option `lock_wait`), and with `40P01` in a circle.
* `Plan::Lock` stands between sorting and `LIMIT`, so `ORDER BY .. LIMIT 1 FOR UPDATE SKIP LOCKED` locks one row.

Different from PostgreSQL:

* `SERIALIZABLE` looks at whole tables, so it gives up more often.
* `FOR SHARE` lets nobody else have the row; two of them wait for each other.
* The wait has an end even without `lock_timeout`, and a statement outside of a transaction then gets `40001`.
* `COPY FROM` in a transaction does not wait, because its input can be read only once.
* `FOR UPDATE` for a view next to a `WITH` clause is refused.

## Statements with several parts

`WITH x AS (UPDATE ..)` makes a `Work`: the changes whose rows the statement needs, the statement itself and
the changes that run after it. All of them see the tables as they were before. For that, a table that one part
changes and a later one reads is copied first (`Env::freeze`), so its rows must fit into memory. A row that
one part has changed is left alone by the others, as in PostgreSQL. `MERGE` decides for all rows what to do
before it writes the first one.

## Full-text search

`tsvector`, `tsquery` and their functions work as in PostgreSQL 18, with the configurations `english` (the default),
`turkish` and `simple`. Values are kept as the text that PostgreSQL shows. Checked against PostgreSQL: the words of
896 statements in `calls_fulltext.txt`, 36,170 English words and 96,413 Turkish words (mostly made of stems and random
endings).

- `text @@ text` means `to_tsvector(text) @@ plainto_tsquery(text)`. Before, it used rules of our own, which are still
  there as `fts_match`, `fts_rank` and `bm25` with an index `USING fts`. `@@` does not use that index.
- An index `USING gin` on a `tsvector` column holds its words. For a text, make a generated column:
  `v tsvector GENERATED ALWAYS AS (to_tsvector('turkish', body)) STORED`.
- As in PostgreSQL, `I` becomes `i` and not `ı`, so `IŞIK` is not found with `ışık`.
- Not there, with a clear error: other languages, an index on `to_tsvector(...)` itself, `ts_headline`, `ts_rewrite`,
  `ts_debug`, `ts_parse`, `ts_lexize`, the binary format of the two types, `ORDER BY` a `tsvector`.
