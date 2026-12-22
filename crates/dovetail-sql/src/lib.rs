pub mod ast;
pub mod lexer;
pub mod parser;

pub use ast::*;
pub use parser::{parse_expr_sql, parse_sql, rename_column_in_expr};

/// Splits a multi-statement SQL script separated by `;` into individual non-empty statement slices.
/// Correctly ignores `;` inside single-quoted strings (`'...'` with `''` escapes), double-quoted
/// identifiers (`"..."`), line comments (`-- ...`), block comments (`/* ... */`), and `CREATE TRIGGER`
/// `BEGIN ... END` blocks (including nested `CASE ... END` expressions inside trigger bodies).
pub fn split_sql_statements(sql: &str) -> Vec<&str> {
    let bytes = sql.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut stmt_start = 0usize;
    let mut has_code = false;
    let mut prev_word_create = false;
    let mut in_trigger_def = false;
    let mut block_depth = 0usize;
    let mut case_depth = 0usize;

    while i < n {
        let b = bytes[i];
        // Whitespace
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `-- ...`
        if b == b'-' && i + 1 < n && bytes[i + 1] == b'-' {
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */`
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < n && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(n);
            continue;
        }
        // Single-quoted string literal
        if b == b'\'' {
            has_code = true;
            prev_word_create = false;
            i += 1;
            while i < n {
                if bytes[i] == b'\'' {
                    if i + 1 < n && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Double-quoted identifier
        if b == b'"' {
            has_code = true;
            prev_word_create = false;
            i += 1;
            while i < n {
                if bytes[i] == b'"' {
                    if i + 1 < n && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Statement terminator `;` (only splits when outside trigger BEGIN..END blocks)
        if b == b';' {
            if block_depth == 0 {
                if has_code {
                    let slice = sql[stmt_start..i].trim();
                    if !slice.is_empty() {
                        out.push(slice);
                    }
                }
                stmt_start = i + 1;
                has_code = false;
                prev_word_create = false;
                in_trigger_def = false;
                case_depth = 0;
            }
            i += 1;
            continue;
        }
        // Identifier / keyword
        if b.is_ascii_alphabetic() || b == b'_' {
            has_code = true;
            let w_start = i;
            i += 1;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &sql[w_start..i];
            if !in_trigger_def {
                if word.eq_ignore_ascii_case("CREATE") {
                    prev_word_create = true;
                } else if prev_word_create && word.eq_ignore_ascii_case("TRIGGER") {
                    in_trigger_def = true;
                    prev_word_create = false;
                } else if prev_word_create
                    && (word.eq_ignore_ascii_case("OR")
                        || word.eq_ignore_ascii_case("REPLACE")
                        || word.eq_ignore_ascii_case("TEMP")
                        || word.eq_ignore_ascii_case("TEMPORARY"))
                {
                    // keep prev_word_create = true
                } else {
                    prev_word_create = false;
                }
            } else if word.eq_ignore_ascii_case("BEGIN") {
                block_depth += 1;
            } else if word.eq_ignore_ascii_case("CASE") {
                case_depth += 1;
            } else if word.eq_ignore_ascii_case("END") {
                if case_depth > 0 {
                    case_depth -= 1;
                } else if block_depth > 0 {
                    block_depth -= 1;
                }
            }
            continue;
        }

        has_code = true;
        prev_word_create = false;
        i += 1;
    }

    if has_code {
        let tail = sql[stmt_start..].trim();
        if !tail.is_empty() {
            out.push(tail);
        }
    }
    out
}

/// Parses a semicolon-separated SQL batch into `(Statement, raw_slice)` pairs.
pub fn parse_sql_batch(sql: &str) -> dovetail_common::Result<Vec<(Statement, &str)>> {
    let slices = split_sql_statements(sql);
    let mut out = Vec::with_capacity(slices.len());
    for s in slices {
        out.push((parse_sql(s)?, s));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_complex_join_and_postgresql_jsonb_sql() {
        let sql = r#"
            SELECT u.name, COUNT(*) AS order_cnt, SUM(o.amount) AS total_amt
            FROM users u
            INNER JOIN orders o ON u.id = o.user_id
            LEFT JOIN products p ON o.product_id = p.id
            WHERE o.doc @> '{"tags":["vip"]}'
              AND o.doc #>> '{shipping,address,city}' = 'Istanbul'
              AND (o.doc ->> 'priority')::BOOL = TRUE
              AND o.doc ? 'shipping'
            GROUP BY u.name
            HAVING COUNT(*) >= 2
            ORDER BY total_amt DESC
            LIMIT 10 OFFSET 0
        "#;
        let stmt = parse_sql(sql).unwrap();
        let Statement::Select(sel) = stmt else {
            panic!("Expected SELECT");
        };
        assert_eq!(sel.projection.len(), 3);
        assert_eq!(sel.from.as_ref().unwrap().effective_name(), "u");
        assert_eq!(sel.joins.len(), 2);
        assert_eq!(sel.joins[0].join_type, JoinType::Inner);
        assert_eq!(sel.joins[1].join_type, JoinType::Left);
        assert_eq!(sel.limit, Some(10));
        assert_eq!(sel.offset, Some(0));

        // CREATE INDEX USING GIN + Expression Index
        let idx1 = parse_sql("CREATE INDEX idx_gin ON orders USING GIN (doc)").unwrap();
        assert!(matches!(
            idx1,
            Statement::CreateIndex(CreateIndexStmt {
                method: IndexMethod::Gin,
                ..
            })
        ));
        let idx2 =
            parse_sql("CREATE INDEX idx_city ON orders ((doc ->> '$.shipping.address.city'))")
                .unwrap();
        assert!(matches!(
            idx2,
            Statement::CreateIndex(CreateIndexStmt {
                target: IndexTarget::JsonPathExpr { .. },
                ..
            })
        ));
    }

    #[test]
    fn parses_cte_subqueries_set_ops_lateral_json_tvf_and_alter_table() {
        let sql = r#"
            WITH vip_users AS (SELECT id, name FROM users WHERE tier = 'gold')
            SELECT v.name, item.value ->> 'sku' AS sku
            FROM vip_users v
            INNER JOIN orders o ON v.id = o.user_id
            CROSS JOIN LATERAL jsonb_array_elements(o.doc -> 'items') AS item
            WHERE o.id IN (SELECT id FROM orders WHERE amount > 100)
              AND EXISTS (SELECT 1 FROM users WHERE id = o.user_id)
            UNION ALL
            SELECT 'anon', 'none'
            ORDER BY name ASC
            LIMIT 5
        "#;
        let stmt = parse_sql(sql).unwrap();
        let Statement::Select(sel) = stmt else {
            panic!("Expected SELECT");
        };
        assert_eq!(sel.ctes.len(), 1);
        assert_eq!(sel.ctes[0].name, "vip_users");
        assert!(sel.set_op.is_some());
        assert_eq!(sel.joins.len(), 2);
        assert!(matches!(
            sel.joins[1].right,
            TableFactor::TableFunction { lateral: true, .. }
        ));

        assert!(matches!(
            parse_sql("CREATE TABLE t (id SERIAL PRIMARY KEY, code TEXT UNIQUE DEFAULT 'N/A')")
                .unwrap(),
            Statement::CreateTable(_)
        ));
        assert!(matches!(
            parse_sql("ALTER TABLE t ADD COLUMN score INT DEFAULT 0").unwrap(),
            Statement::AlterTable {
                op: AlterTableOp::AddColumn(_),
                ..
            }
        ));
        assert!(matches!(
            parse_sql("ALTER TABLE t DROP COLUMN score").unwrap(),
            Statement::AlterTable {
                op: AlterTableOp::DropColumn(_),
                ..
            }
        ));
        assert!(matches!(
            parse_sql("ANALYZE users").unwrap(),
            Statement::Analyze {
                table_name: Some(_)
            }
        ));
    }

    #[test]
    fn parses_grup4_upsert_returning_windows_recursive_views_savepoints_composite_fk() {
        // 1. UPSERT + RETURNING
        let ins = parse_sql(
            "INSERT INTO users (id, email, score) VALUES (1, 'a@b.c', 10)
             ON CONFLICT (email) DO UPDATE SET score = score + EXCLUDED.score
             RETURNING id, score",
        )
        .unwrap();
        let Statement::Insert(ins_stmt) = ins else {
            panic!("Expected INSERT");
        };
        assert!(ins_stmt.on_conflict.is_some());
        assert_eq!(ins_stmt.returning.as_ref().map(|r| r.len()), Some(2));

        // 2. INSERT ... SELECT ... RETURNING *
        let ins_sel = parse_sql("INSERT INTO archive SELECT id, name FROM users RETURNING *").unwrap();
        let Statement::Insert(ins_sel_stmt) = ins_sel else {
            panic!("Expected INSERT SELECT");
        };
        assert!(matches!(ins_sel_stmt.source, InsertSource::Query(_)));
        assert!(ins_sel_stmt.returning.is_some());

        // 3. Window Functions + WITH RECURSIVE
        let win = parse_sql(
            "WITH RECURSIVE nums(n) AS (
                 SELECT 1
                 UNION ALL
                 SELECT n + 1 FROM nums WHERE n < 5
             )
             SELECT n, ROW_NUMBER() OVER (ORDER BY n DESC) AS rn,
                    SUM(n) OVER (PARTITION BY n ORDER BY n ASC) AS run_sum
             FROM nums",
        )
        .unwrap();
        let Statement::Select(sel) = win else {
            panic!("Expected SELECT");
        };
        assert_eq!(sel.ctes.len(), 1);
        assert!(sel.ctes[0].recursive);
        assert_eq!(sel.ctes[0].columns, Some(vec!["n".to_string()]));

        // 4. Views, Savepoints, Composite Index, Foreign Keys
        assert!(matches!(
            parse_sql("CREATE OR REPLACE VIEW v_top AS SELECT id FROM users WHERE score > 50").unwrap(),
            Statement::CreateView { or_replace: true, .. }
        ));
        assert!(matches!(
            parse_sql("DROP VIEW IF EXISTS v_top").unwrap(),
            Statement::DropView { if_exists: true, .. }
        ));
        assert!(matches!(
            parse_sql("SAVEPOINT sp1").unwrap(),
            Statement::Savepoint(_)
        ));
        assert!(matches!(
            parse_sql("ROLLBACK TO SAVEPOINT sp1").unwrap(),
            Statement::RollbackToSavepoint(_)
        ));
        assert!(matches!(
            parse_sql("RELEASE SAVEPOINT sp1").unwrap(),
            Statement::ReleaseSavepoint(_)
        ));
        assert!(matches!(
            parse_sql("CREATE INDEX idx_dept_role ON staff (dept, role)").unwrap(),
            Statement::CreateIndex(CreateIndexStmt {
                target: IndexTarget::Columns(cols),
                ..
            }) if cols == vec!["dept", "role"]
        ));
        let fk_tbl = parse_sql(
            "CREATE TABLE orders (
                id BIGINT PRIMARY KEY,
                user_id BIGINT REFERENCES users(id) ON DELETE CASCADE,
                team_id BIGINT,
                FOREIGN KEY (team_id) REFERENCES teams(id) ON DELETE SET NULL
            )",
        )
        .unwrap();
        let Statement::CreateTable(ct) = fk_tbl else {
            panic!("Expected CREATE TABLE");
        };
        assert_eq!(
            ct.columns[1].foreign_key.as_ref().map(|fk| fk.on_delete),
            Some(ForeignKeyAction::Cascade)
        );
        assert_eq!(
            ct.columns[2].foreign_key.as_ref().map(|fk| fk.on_delete),
            Some(ForeignKeyAction::SetNull)
        );
    }

    #[test]
    fn parses_grup5_ddl_constraints_triggers_partial_idx_and_advanced_joins_queries() {
        // 1. CHECK, Composite PK, Composite UNIQUE, ON UPDATE CASCADE, TEMP TABLE
        let ct = parse_sql(
            "CREATE TEMP TABLE enrollments (
                student_id BIGINT REFERENCES students(id) ON DELETE CASCADE ON UPDATE CASCADE,
                course_id BIGINT,
                grade INT CHECK (grade >= 0 AND grade <= 100),
                code TEXT,
                PRIMARY KEY (student_id, course_id),
                UNIQUE (course_id, code),
                CHECK (student_id > 0)
            )",
        )
        .unwrap();
        let Statement::CreateTable(ct_stmt) = ct else {
            panic!("Expected CREATE TABLE");
        };
        assert!(ct_stmt.temporary);
        assert_eq!(ct_stmt.primary_key_cols, vec!["student_id", "course_id"]);
        assert_eq!(ct_stmt.unique_groups, vec![vec!["course_id", "code"]]);
        assert_eq!(ct_stmt.checks.len(), 2);
        assert_eq!(
            ct_stmt.columns[0].foreign_key.as_ref().map(|f| f.on_update),
            Some(ForeignKeyAction::Cascade)
        );

        // 2. CTAS, ALTER RENAME TABLE / COLUMN, DROP INDEX, TRUNCATE, Partial Index
        assert!(matches!(
            parse_sql("CREATE TABLE summary AS SELECT dept, COUNT(*) AS cnt FROM staff GROUP BY dept").unwrap(),
            Statement::CreateTable(CreateTableStmt { as_query: Some(_), .. })
        ));
        assert!(matches!(
            parse_sql("ALTER TABLE old_t RENAME TO new_t").unwrap(),
            Statement::AlterTable { op: AlterTableOp::RenameTable(n), .. } if n == "new_t"
        ));
        assert!(matches!(
            parse_sql("ALTER TABLE new_t RENAME COLUMN a TO b").unwrap(),
            Statement::AlterTable { op: AlterTableOp::RenameColumn { old_name, new_name }, .. }
                if old_name == "a" && new_name == "b"
        ));
        assert!(matches!(
            parse_sql("DROP INDEX IF EXISTS idx_x").unwrap(),
            Statement::DropIndex { if_exists: true, .. }
        ));
        assert!(matches!(
            parse_sql("TRUNCATE TABLE new_t").unwrap(),
            Statement::TruncateTable { name } if name == "new_t"
        ));
        assert!(matches!(
            parse_sql("CREATE INDEX idx_active ON users (email) WHERE active = TRUE").unwrap(),
            Statement::CreateIndex(CreateIndexStmt { predicate: Some(_), .. })
        ));

        // 3. CREATE / DROP TRIGGER
        let trig = parse_sql(
            "CREATE TRIGGER trg_audit AFTER INSERT ON orders FOR EACH ROW
             BEGIN
                 INSERT INTO audit_log VALUES (NEW.id, 'inserted');
             END",
        )
        .unwrap();
        let Statement::CreateTrigger(ts) = trig else {
            panic!("Expected CREATE TRIGGER");
        };
        assert_eq!(ts.timing, TriggerTiming::After);
        assert_eq!(ts.event, TriggerEvent::Insert);
        assert_eq!(ts.body_sqls.len(), 1);
        assert!(matches!(
            parse_sql("DROP TRIGGER IF EXISTS trg_audit").unwrap(),
            Statement::DropTrigger { if_exists: true, .. }
        ));

        // 4. FULL OUTER / NATURAL / USING JOIN, UPDATE FROM, DELETE USING, DISTINCT ON, ROLLUP/CUBE/GROUPING SETS, FILTER
        let q = parse_sql(
            "SELECT DISTINCT ON (a.dept) a.dept,
                    COUNT(*) FILTER (WHERE a.sal > 100) AS high_cnt
             FROM a
             FULL OUTER JOIN b USING (id)
             NATURAL LEFT JOIN c
             GROUP BY ROLLUP (a.dept, a.role)
             ORDER BY a.dept ASC",
        )
        .unwrap();
        let Statement::Select(sel) = q else {
            panic!("Expected SELECT");
        };
        assert_eq!(sel.distinct_on.len(), 1);
        assert_eq!(sel.joins.len(), 2);
        assert_eq!(sel.joins[0].join_type, JoinType::Full);
        assert_eq!(sel.joins[0].using_cols, vec!["id"]);
        assert!(sel.joins[1].natural);
        assert_eq!(sel.grouping_sets.as_ref().map(|g| g.len()), Some(3));

        assert!(matches!(
            parse_sql("UPDATE a SET val = b.val FROM b WHERE a.id = b.id RETURNING a.id").unwrap(),
            Statement::Update(UpdateStmt { from: Some(_), returning: Some(_), .. })
        ));
        assert!(matches!(
            parse_sql("DELETE FROM a USING b WHERE a.id = b.id RETURNING a.id").unwrap(),
            Statement::Delete(DeleteStmt { using: Some(_), returning: Some(_), .. })
        ));
    }

    #[test]
    fn parses_grup6_window_frames_datetime_regex_system_catalog_and_copy() {
        let win = parse_sql(
            "SELECT id,
                    AVG(val) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS mov_avg,
                    NTILE(3) OVER (ORDER BY val DESC) AS tile
             FROM t
             WHERE name ~ '^[A-Z][a-z]+$' AND name !~* 'test'",
        )
        .unwrap();
        let Statement::Select(sel) = win else {
            panic!("Expected SELECT");
        };
        if let SelectItem::Expr {
            expr: Expr::Function { over: Some(spec), .. },
            ..
        } = &sel.projection[1]
        {
            assert_eq!(
                spec.frame,
                Some(WindowFrame {
                    start: WindowFrameBound::Preceding(1),
                    end: WindowFrameBound::Following(1),
                })
            );
        } else {
            panic!("Expected window frame on AVG");
        }

        // EXTRACT, INTERVAL, CURRENT_TIMESTAMP, POSITION
        assert!(parse_sql(
            "SELECT EXTRACT(YEAR FROM CURRENT_TIMESTAMP + INTERVAL '7 days'), POSITION('bc' IN 'abcd')"
        )
        .is_ok());

        // EXPLAIN ANALYZE, SHOW, DESCRIBE, PRAGMA, COPY, information_schema.tables
        assert!(matches!(
            parse_sql("EXPLAIN ANALYZE SELECT * FROM information_schema.tables").unwrap(),
            Statement::ExplainAnalyze(_)
        ));
        assert!(matches!(
            parse_sql("SHOW TABLES").unwrap(),
            Statement::Show(ShowKind::Tables)
        ));
        assert!(matches!(
            parse_sql("SHOW INDEXES FROM users").unwrap(),
            Statement::Show(ShowKind::Indexes(Some(t))) if t == "users"
        ));
        assert!(matches!(
            parse_sql("DESCRIBE users").unwrap(),
            Statement::DescribeTable(t) if t == "users"
        ));
        assert!(matches!(
            parse_sql("PRAGMA table_info(users)").unwrap(),
            Statement::Pragma { name, arg: Some(t) } if name == "table_info" && t == "users"
        ));
        let cp = parse_sql("COPY users (id, name) TO '/tmp/u.csv' WITH (FORMAT CSV, HEADER TRUE, DELIMITER ';')").unwrap();
        let Statement::Copy(cp_stmt) = cp else {
            panic!("Expected COPY");
        };
        assert_eq!(cp_stmt.direction, CopyDirection::To);
        assert_eq!(cp_stmt.delimiter, ';');
        assert!(cp_stmt.header);
    }

    #[test]
    fn parses_decimal_date_time_uuid_array_and_unique_index() {
        let ct = parse_sql(
            "CREATE TABLE ledger (
                id BIGINT PRIMARY KEY,
                amount DECIMAL(18, 4),
                d DATE,
                t TIME,
                uid UUID,
                tags TEXT[],
                nums INT[]
            )",
        )
        .unwrap();
        let Statement::CreateTable(ct_stmt) = ct else {
            panic!("Expected CREATE TABLE");
        };
        assert_eq!(ct_stmt.columns[1].data_type, dovetail_common::DataType::Decimal);
        assert_eq!(ct_stmt.columns[2].data_type, dovetail_common::DataType::Date);
        assert_eq!(ct_stmt.columns[3].data_type, dovetail_common::DataType::Time);
        assert_eq!(ct_stmt.columns[4].data_type, dovetail_common::DataType::Uuid);
        assert_eq!(ct_stmt.columns[5].data_type, dovetail_common::DataType::Array);
        assert_eq!(ct_stmt.columns[6].data_type, dovetail_common::DataType::Array);

        assert!(parse_sql(
            "SELECT DECIMAL '0.1' + DECIMAL '0.2', DATE '2026-06-15', TIME '14:30:05.5',
                    UUID '550e8400-e29b-41d4-a716-446655440000', ARRAY['a', 'b'], tags[1]
             FROM ledger"
        )
        .is_ok());

        let uq = parse_sql(
            "CREATE UNIQUE INDEX idx_active_email ON users (email) WHERE active = TRUE",
        )
        .unwrap();
        assert!(matches!(
            uq,
            Statement::CreateIndex(CreateIndexStmt {
                unique: true,
                predicate: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn splits_and_parses_multi_statement_sql_batches() {
        // Empty / comment-only input
        assert!(split_sql_statements(" ;;; -- only comment\n /* block; */ ").is_empty());

        // Strings, escaped quotes, comments, transactions, and triggers with CASE..END
        let script = r#"
            -- setup tables
            CREATE TABLE items (id BIGINT PRIMARY KEY, label TEXT);
            CREATE TABLE audit (id SERIAL PRIMARY KEY, note TEXT);
            CREATE TRIGGER trg_items AFTER INSERT ON items FOR EACH ROW
            BEGIN
                INSERT INTO audit (note) VALUES (CASE WHEN NEW.id > 0 THEN 'ok;pos' ELSE 'neg''s;v' END);
                INSERT INTO audit (note) VALUES ('second;entry');
            END;
            BEGIN;
            INSERT INTO items VALUES (1, 'hello; world'), (2, 'it''s; fine');
            SELECT * FROM items; /* trailing ; comment */
            COMMIT;
        "#;
        let parts = split_sql_statements(script);
        assert_eq!(parts.len(), 7, "Unexpected split parts: {:?}", parts);
        let parsed = parse_sql_batch(script).unwrap();
        assert_eq!(parsed.len(), 7);
        assert!(matches!(parsed[0].0, Statement::CreateTable(_)));
        assert!(matches!(parsed[2].0, Statement::CreateTrigger(_)));
        assert!(matches!(parsed[3].0, Statement::Begin));
        assert!(matches!(parsed[4].0, Statement::Insert(_)));
        assert!(matches!(parsed[5].0, Statement::Select(_)));
        assert!(matches!(parsed[6].0, Statement::Commit));

        // VACUUM INTO literal & parameter
        assert!(matches!(
            parse_sql("VACUUM INTO 'yedek.dtdb'").unwrap(),
            Statement::VacuumInto(Expr::Literal(Literal::String(ref s))) if s == "yedek.dtdb"
        ));
        assert!(matches!(
            parse_sql("VACUUM INTO $1").unwrap(),
            Statement::VacuumInto(Expr::Param(1))
        ));
    }
}
