# SQL core

How a statement is executed, and why it is built this way. The reference for results is PostgreSQL 18;
`crates/dovetail-pgwire/tests/sql_conformance.rs` compares about 2700 cases with its recorded answers.

## Stages

1. **Parser** (`dovetail-sql`): text to syntax tree. It decides nothing about names or types. What is not
   supported is an error, never skipped.
2. **Analyzer** (`dovetail-db/src/sql/`): syntax tree to plan. Every column reference becomes a position and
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
