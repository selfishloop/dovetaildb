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
   whose plan proves that it gives the same result. There is no switch that turns them off; the suite
   compares their answers with those of PostgreSQL.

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

* Waiting ends with `55P03` after `lock_timeout` (or the option `lock_wait`), and with `40P01` in a circle, also
  one with tables or the schema. What waits undoes its statement first, except where it waits until others are
  done with the rows of a table.
* `Plan::Lock` stands between sorting and `LIMIT`, so `ORDER BY .. LIMIT 1 FOR UPDATE SKIP LOCKED` locks one row.

Different from PostgreSQL:

* `SERIALIZABLE` looks at whole tables, so it gives up more often.
* `FOR SHARE` lets nobody else have the row; two of them wait for each other.
* The server waits without an end, but the library for 5 seconds at most (`lock_wait`), because a thread with
  two connections could wait for itself. A statement outside of a transaction then gets `40001`.
* `COPY FROM` in a transaction does not wait, because its input can be read only once.
* `FOR UPDATE` for a view next to a `WITH` clause is refused.

## Statements with several parts

`WITH x AS (UPDATE ..)` makes a `Work`: the changes whose rows the statement needs, the statement itself and
the changes that run after it. All of them see the tables as they were before. For that, a table that one part
changes and a later one reads is copied first (`Env::freeze`), so its rows must fit into memory. A row that
one part has changed is left alone by the others, as in PostgreSQL. `MERGE` decides for all rows what to do
before it writes the first one.

## Writing through views

`analyze/view.rs` turns a statement on a view into one on the table below it. The columns of the view become
expressions over a row of the table, and its conditions choose the rows, so the rest of the work is that of a
table. Which views can be written to is decided as in PostgreSQL. `WITH CHECK OPTION` gives `ViewCheck`s that are
tested after the row has been written; statements that have some do not take the shortcuts for plain rows.

Different from PostgreSQL:

* A condition with a subquery on the table that is written to, for each row, is refused with `0A000`.

## Materialized views

A materialized view is a table whose entry in the catalog also has the text of its query (`Materialized`). So
indexes, `VACUUM` and backups treat it as any table; `Context::table` refuses it for everything that writes.
`REFRESH` writes a new tree and builds the indexes again, as `TRUNCATE` does. Others read the old rows until it is
committed, with and without `CONCURRENTLY`. Versions before 0.2.0-beta.4 see a table in such a file.

## Memory

Every step of a query may keep about `work_mem` (16 MB unless `SET`) in memory, all its threads together.
What is larger goes to temporary files that have no name and vanish with the process:

* `sort.rs`: sorted runs, which are merged. Rows that are equal stay in their order.
* `join.rs`: a hash table may take twice as much. Then both sides are divided by their keys into 32 parts.
  The first part stays in memory, so that rows come before everything was read.
* `group.rs`: the rows of groups that come when the memory is full are divided in the same way.
* `window.rs`: rows come sorted. Only the partition is kept, or the equal rows for `row_number`, `rank`,
  `dense_rank` and running sums.
* Cursors, also those of `DECLARE`, keep 1 MB of their rows in memory.

Still in memory as a whole: the keys of `DISTINCT` and `UNION`, the values of `count(DISTINCT ..)`, CTEs that are
read twice, one large partition of other window functions, the side of a correlated subquery that is
looked up, and results that `execute_sql` returns. If the process has opened an
encrypted database, the files are encrypted (ChaCha20) with keys that are only in memory. They are not checked
for changes that somebody makes while the statement runs.

## Databases of a server

A file is one database, and the server gives it to every client, whatever name it asks for. `CREATE DATABASE x`
makes another file in the folder `<file>.databases`, and clients that ask for `x` get that one. It is there for tools
that need a database for a while, such as `prisma migrate dev` and test runners. A name that clients have used for
the main file is taken as long as the server runs. After a new start it is not known any more, so create a database
only under a name that no program uses for the main file. A program without the server opens more files instead.

## Full-text search

`tsvector`, `tsquery` and their functions work as in PostgreSQL 18, with the configurations `english` (the default),
`turkish` and `simple`. Values are kept as the text that PostgreSQL shows. Checked against PostgreSQL: the words of
896 statements in `calls_fulltext.txt`, 12,000 texts of random letters and signs, 36,170 English words and 96,413 Turkish words (mostly made of stems and random
endings).

- `text @@ text` means `to_tsvector(text) @@ plainto_tsquery(text)`. Before, it used rules of our own, which are still
  there as `fts_match`, `fts_rank` and `bm25` with an index `USING fts`. `@@` does not use that index.
- An index `USING gin` holds the words of a `tsvector` column or of an expression such as
  `to_tsvector('turkish', body)`. As in PostgreSQL, the expression must name the configuration, and only conditions
  with the same expression use the index. A generated column
  (`v tsvector GENERATED ALWAYS AS (to_tsvector('turkish', body)) STORED`) needs more space, but the words are not made
  again for the rows that are found. With an index on the expression this is only necessary for searches with
  `<->`, `!` or weights, and for rows that others change meanwhile. So `a & b` that finds 44,154 of 100,000 rows takes
  30 ms (PostgreSQL 15 ms), but `a <-> b` 1 s (PostgreSQL 1.3 s).
- `ts_headline` takes a text, with the options of PostgreSQL. Of 4,805 random calls one gave another part of the text,
  for a query with `!(a <3> b) <-> c`. The forms for `json` and `jsonb` are not there.
- As in PostgreSQL, `I` becomes `i` and not `ı`, so `IŞIK` is not found with `ışık`.
- Not there, with a clear error: other languages, `ts_rewrite`, `ts_stat`,
  `ts_debug`, `ts_parse`, `ts_lexize`, the binary format of the two types, `ORDER BY` a `tsvector`.

## Enumeration types

`CREATE TYPE .. AS ENUM`, `ALTER TYPE` (add a value, rename a value, rename the type, change its schema) and
`DROP TYPE`. A row holds a number for each label, and the numbers are in the order of the labels, so comparisons,
indexes and `ORDER BY` need no names. New labels get a number between their neighbours. After 32 new labels at the
same place there is no room left, and the next one gets `0A000`.

Outside of the engine a label is a text: in results, as a parameter and in `COPY`. The typed row API
(`get_row_i64` and similar) sees the numbers.

Different from PostgreSQL:

* A value that was added in a transaction can be used in the same one (PostgreSQL: `55P04`).
* `DROP TYPE .. CASCADE` is refused if it would take the last column of a table.
* No temporary types, and no row type of a table as the type of a column.

## Order of index columns

`DESC` and `NULLS FIRST` in `CREATE INDEX` are kept and shown in the definition, but the entries of an index are
always ascending. It can be read in both directions, and rows with NULL are given out first or last, as `ORDER BY` wants.

An index on a single column does not hold the rows with NULL. It only has one mark for up to 256 neighbouring rows if
one of them is NULL, which costs next to nothing, and `ORDER BY c DESC LIMIT 20` looks for NULL there. Marks stay when
such rows get a value, until `REINDEX`; if too many are old, the query reads the table as it would without the index. It
also does if there is a second sort key and NULL is in more than about an eighth of the table. Indexes from files of
earlier versions have no marks until `REINDEX TABLE t`; their answers are right, but such a query reads the table.

## Long values and REINDEX

Values of any length can be in a B-tree index and in `UNIQUE`, where PostgreSQL has a limit of about 2,700 bytes after
compression. An index keeps the start of a long value (1,000 bytes, less with several columns) and a SHA-256 hash of all
of it. Rows that it finds are always compared with the full value.

Indexes from files of earlier versions still refuse rows with keys of more than 2,048 bytes (`54000`) until they are
built again. `REINDEX TABLE t` does that for all indexes of a table and `REINDEX INDEX i` for one. Writers of the table
wait until the transaction ends, also with `CONCURRENTLY`. `REINDEX SCHEMA`, `DATABASE` and `SYSTEM` are not supported.

`USING hash` is accepted with the restrictions of PostgreSQL and makes an ordinary B-tree index, which is also what
`pg_indexes` shows.

## Constraints that wait, and triggers switched off

`UNIQUE`, `PRIMARY KEY` and foreign keys can be `DEFERRABLE`. Such a unique key is checked at the end of the statement, so
that `UPDATE t SET id = id + 1` works in any order of the rows. With `INITIALLY DEFERRED` or after `SET CONSTRAINTS ..
DEFERRED` it is checked at the end of the transaction. As in PostgreSQL, `ON CONFLICT` cannot use such a key and foreign
keys cannot refer to it (`55000`). Writing a unique key locks it until the end of the transaction, so another transaction
that writes the same key waits.

An integer primary key is normally the key of the rows in storage. A `DEFERRABLE` one is not, but has an index of its own.
It needs more space and time than the usual one, so it should only be used where checking late is needed. The Rust
functions that write rows without SQL, such as `insert_batch_i64`, check it at once.

`ALTER TABLE t DISABLE TRIGGER name | USER | ALL` and `ENABLE [ALWAYS | REPLICA] TRIGGER`. `ALL` also means foreign keys:
those of the table are not checked, and changes in it do nothing in tables that refer to it. Rows that were written in the
meantime are not checked when it is switched on again. `ENABLE REPLICA` means never, since there is no replication.

## Indexes on expressions

`CREATE INDEX .. ON t (lower(mail))`, several keys, `UNIQUE`, `WHERE`, `INCLUDE (..)` and
`ON CONFLICT (lower(mail))`. An index is used if the statement has the same expression. The expression may only use
functions whose result depends on nothing but their arguments.

## Depth of a statement

A statement may have 5000 levels, JSON 500; deeper ones get `54001`. Functions that call themselves ask how much of
the stack is left and go on in a new one (`dovetail_common::stack`). Builds without optimization need much more stack
for each level, so their limits are 500 and 200.

## JSON with words of its own

The syntax of the SQL standard, as in PostgreSQL 18:

| What | |
|---|---|
| `JSON_TABLE(doc, path COLUMNS (..))` | rows from a document, with `FOR ORDINALITY`, `EXISTS`, `NESTED PATH`, defaults and `PASSING` |
| `JSON_VALUE`, `JSON_QUERY`, `JSON_EXISTS` | one value, a part, or a test, with `RETURNING`, `ON EMPTY` and `ON ERROR` |
| `JSON_OBJECT`, `JSON_ARRAY`, `JSON_OBJECTAGG`, `JSON_ARRAYAGG` | with `NULL` or `ABSENT ON NULL`, `WITH UNIQUE KEYS` and `RETURNING` |
| `JSON`, `JSON_SCALAR`, `JSON_SERIALIZE`, `IS JSON` | conversions and tests |

Two answers differ on purpose: `json_serialize` of a `jsonb` gives its text, where PostgreSQL 18 gives an empty one, and
a `DEFAULT` that cannot be calculated is an error only if it is needed.

## EXPLAIN

`EXPLAIN` shows the plan of a query, `INSERT`, `UPDATE`, `DELETE` or `MERGE` with the words of PostgreSQL. `EXPLAIN ANALYZE`
also **runs the statement**, changes included, and adds what every step really did: rows, time, how often it ran, and
how many rows its filter left out.

| Option | |
|---|---|
| `ANALYZE` | run it and measure |
| `FORMAT JSON` | one `json` value in place of lines; `XML` and `YAML` are an error |
| `COSTS OFF`, `TIMING OFF`, `SUMMARY OFF` | leave out the expected rows, the times of the steps, the times of planning and running |
| `VERBOSE` | schemas and output columns |
| `BUFFERS`, `WAL`, `MEMORY`, `SETTINGS`, `SERIALIZE` | accepted, but show nothing |

Not as in PostgreSQL:

- There are no costs, only the number of rows that is expected. The plans are our own, so the steps can differ.
- As there, rows and times are those of one loop. If several threads read a table, each of them counts as a loop.
- Some joins and subqueries find their first rows with an index and build a hash table if there are too many
  (`Index Alternative`). `ANALYZE` shows the ways that were taken.
- If the storage counts, changes or deletes rows without giving them to the next step, the time of the scan contains that
  work. For counts, and for one row by its key, nobody knows how many the filter left out, and that line is missing.
- `EXPLAIN` of `EXECUTE`, `DECLARE` and `CREATE TABLE AS` is not supported.

## Blanks at the end of char(n)

As in PostgreSQL, blanks at the end of a `char(n)` or `bpchar` do not count when values are compared, grouped or looked
up, and `bpchar` without a length can have primary keys, unique constraints and indexes. Of several equal values,
`DISTINCT`, `GROUP BY`, `UNION` and `greatest` show the first one with the blanks that it has. With several grouping sets
the value is shown without them. Arrays of `bpchar` cannot have an index.

## Tools

The listing commands of `psql` (`\d` and its relatives) work with the server, and so do the queries with which DBeaver and
pgAdmin show tables, columns, keys and indexes. System tables and functions are there because such programs ask for
them, not to have all of PostgreSQL. `pg_get_viewdef` gives the text of a view as it was written.

- `pg_stat_activity` shows the clients of the server with their current or last statement. `pg_cancel_backend` ends the
  statement of a client. `pg_terminate_backend` is not supported.
- `tableoid` works for tables that have a column which cannot be NULL. The other hidden columns (`ctid`, `xmin`) do not
  exist.
- `pg_dump` does not work.

## LISTEN and NOTIFY

A connection that has said `LISTEN channel` gets every message that others send with `NOTIFY channel, 'text'` or
`pg_notify(channel, text)`, also from triggers. As in PostgreSQL:

- Messages go out when the transaction commits, never after a rollback, and equal ones of a transaction only once. All
  listeners get them in the order of the commits.
- A client of the server that waits outside of a transaction is told at once. In a transaction it is told at its end.
- `LISTEN` and `UNLISTEN` begin to count with the commit.
- A name has up to 63 bytes, a message up to 7999.

Programs that embed the database use `Connection::take_notifications`, and `Connection::on_notification` to be woken up.

Messages are only in memory: who does not listen when they are sent never gets them. Up to 64 MiB wait for a connection
that does not take them; then `NOTIFY` fails with `54000` until it does. Every database has channels of its own.

## Files of older versions

Files of 0.2.0-beta.1 to 0.2.0-beta.3 are opened and upgraded, also after a crash. Older versions cannot open them
afterwards. Times that beta.1 stored for `TIMESTAMPTZ` without regard to the time zone stay as they are.

## How it is tested

| Suite | What it compares |
|---|---|
| `dovetail-pgwire/tests/sql/*.txt` | answers of PostgreSQL 18 to the same statements, through the wire and embedded |
| `dovetail-pgwire/tests/protocol/*.txt` | the messages of PostgreSQL 18, and what common drivers send |
| `dovetail-db/tests` | crashes, recovery, locks, snapshots, indexes next to writers, deep statements |
| `dovetail-pgwire/tests/sqlancer/run.sh` | random databases and queries of [SQLancer](https://github.com/sqlancer/sqlancer), checked for wrong answers |

Statements whose answer differs are listed in `known_failures.txt` and `sql_known_failures.txt`. A test fails if
another one differs, and also if one of these no longer does. An expected answer is never changed to pass a test.

SQLancer is not part of `cargo test` and not of the repository: the script fetches a fixed version of it and applies a
patch that leaves out what DovetailDB does not have (`MONEY`, `INET`, `BIT` and range types, inheritance, and so on).
Run it for a minute per check after changes to the query engine, and for ten minutes per check before a release.
