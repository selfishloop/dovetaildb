pub mod ast;
pub mod keywords;
pub mod lexer;
pub mod parser;

pub use ast::*;
use lexer::Token;
pub use parser::{
    is_path_key, is_reserved, parse_expr_sql, parse_sql, parse_type_sql, pin_types, rename_column_in_expr, replace_literals,
};

/// Splits a script at the `;` between its statements, but not at those inside the body of a trigger.
/// A script that cannot be read is returned as one statement, so that parsing it reports the error.
pub fn split_sql_statements(sql: &str) -> Vec<&str> {
    let Ok((tokens, offsets)) = lexer::tokenize_with_offsets(sql) else { return vec![sql.trim()] };
    let mut statements = vec![];
    let mut start = None;
    // The words of `CREATE [OR REPLACE] [TEMP] TRIGGER`, whose body has statements of its own.
    let (mut creating, mut trigger) = (false, false);
    let (mut blocks, mut cases) = (0usize, 0usize);
    for (token, &offset) in tokens.iter().zip(&offsets) {
        let word = match token {
            Token::Eof => break,
            Token::Semicolon if blocks == 0 => {
                statements.extend(start.take().map(|from: usize| sql[from..offset].trim_end()));
                (creating, trigger, cases) = (false, false, 0);
                continue;
            }
            Token::Ident(word) => word.to_ascii_uppercase(),
            _ => String::new(),
        };
        if trigger {
            match word.as_str() {
                "BEGIN" => blocks += 1,
                "CASE" => cases += 1,
                "END" if cases > 0 => cases -= 1,
                "END" => blocks = blocks.saturating_sub(1),
                _ => {}
            }
        } else {
            trigger = creating && word == "TRIGGER";
            creating = match start {
                None => word == "CREATE",
                Some(_) => creating && matches!(word.as_str(), "OR" | "REPLACE" | "TEMP" | "TEMPORARY"),
            };
        }
        start.get_or_insert(offset);
    }
    statements.extend(start.map(|from| sql[from..].trim_end()));
    statements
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
    use dovetail_common::SqlType;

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
        assert_eq!(sel.limit, Some(Expr::Literal(Literal::Int(10))));
        assert_eq!(sel.offset, Some(Expr::Literal(Literal::Int(0))));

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
            parse_sql("CREATE INDEX idx_city ON orders ((doc -> 'shipping' -> 'address' ->> 'city'))")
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
        assert_eq!(sel.set_ops.len(), 1);
        assert!(sel.set_ops[0].all);
        assert_eq!(sel.joins.len(), 2);
        assert!(matches!(
            sel.joins[1].right,
            TableFactor::Functions { .. }
        ));

        assert!(matches!(
            parse_sql("CREATE TABLE t (id SERIAL PRIMARY KEY, code TEXT UNIQUE DEFAULT 'N/A')")
                .unwrap(),
            Statement::CreateTable(_)
        ));
        assert!(matches!(
            parse_sql("ALTER TABLE t ADD COLUMN score INT DEFAULT 0").unwrap(),
            Statement::AlterTable { ops, .. } if matches!(ops[..], [AlterTableOp::AddColumn { .. }])
        ));
        assert!(matches!(
            parse_sql("ALTER TABLE t DROP COLUMN score").unwrap(),
            Statement::AlterTable { ops, .. } if matches!(ops[..], [AlterTableOp::DropColumn { .. }])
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
        assert_eq!(sel.ctes[0].columns, vec!["n"]);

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
                target,
                ..
            }) if target == IndexTarget::columns(vec!["dept".into(), "role".into()])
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
        let on_delete: Vec<_> = ct
            .constraints
            .iter()
            .filter_map(|c| match &c.kind {
                ConstraintKind::ForeignKey { on_delete, .. } => Some(*on_delete),
                _ => None,
            })
            .collect();
        assert_eq!(on_delete, [ForeignKeyAction::Cascade, ForeignKeyAction::SetNull]);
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
        assert!(matches!(
            &ct_stmt.constraints[..],
            [
                TableConstraint { kind: ConstraintKind::ForeignKey { on_update: ForeignKeyAction::Cascade, .. }, .. },
                TableConstraint { kind: ConstraintKind::Check(_), .. },
                TableConstraint { kind: ConstraintKind::PrimaryKey(key), .. },
                TableConstraint { kind: ConstraintKind::Unique { columns, .. }, .. },
                TableConstraint { kind: ConstraintKind::Check(_), .. },
            ] if *key == ["student_id", "course_id"] && *columns == ["course_id", "code"]
        ));

        // 2. CTAS, ALTER RENAME TABLE / COLUMN, DROP INDEX, TRUNCATE, Partial Index
        assert!(matches!(
            parse_sql("CREATE TABLE summary AS SELECT dept, COUNT(*) AS cnt FROM staff GROUP BY dept").unwrap(),
            Statement::CreateTable(CreateTableStmt { as_query: Some(_), .. })
        ));
        assert!(matches!(
            parse_sql("ALTER TABLE old_t RENAME TO new_t").unwrap(),
            Statement::AlterTable { ops, .. } if ops == [AlterTableOp::RenameTable("new_t".into())]
        ));
        assert!(matches!(
            parse_sql("ALTER TABLE new_t RENAME COLUMN a TO b").unwrap(),
            Statement::AlterTable { ops, .. }
                if ops == [AlterTableOp::RenameColumn { old_name: "a".into(), new_name: "b".into() }]
        ));
        assert!(matches!(
            parse_sql("DROP INDEX IF EXISTS idx_x").unwrap(),
            Statement::DropIndex { if_exists: true, .. }
        ));
        assert!(matches!(
            parse_sql("TRUNCATE TABLE new_t").unwrap(),
            Statement::TruncateTable { names, .. } if names == ["new_t"]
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
        assert_eq!(ts.events, [TriggerEvent::Insert]);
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
        let SelectItem::Expr { expr: Expr::Function(call), .. } = &sel.projection[1] else {
            panic!("Expected a function");
        };
        let one = || Expr::Literal(Literal::Int(1));
        assert_eq!(
            call.over.as_ref().unwrap().frame,
            Some(WindowFrame {
                units: FrameUnits::Rows,
                start: WindowFrameBound::Preceding(one()),
                end: WindowFrameBound::Following(one()),
                exclude: FrameExclude::Nothing,
            })
        );

        // EXTRACT, INTERVAL, CURRENT_TIMESTAMP, POSITION
        assert!(parse_sql(
            "SELECT EXTRACT(YEAR FROM CURRENT_TIMESTAMP + INTERVAL '7 days'), POSITION('bc' IN 'abcd')"
        )
        .is_ok());

        // EXPLAIN ANALYZE, SHOW, DESCRIBE, PRAGMA, COPY, information_schema.tables
        assert!(matches!(
            parse_sql("EXPLAIN ANALYZE SELECT * FROM information_schema.tables").unwrap(),
            Statement::Explain(stmt) if stmt.analyze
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
        assert_eq!(ct_stmt.columns[1].ty, SqlType::Numeric(Some((18, 4))));
        assert_eq!(ct_stmt.columns[2].ty, SqlType::Date);
        assert_eq!(ct_stmt.columns[3].ty, SqlType::Time(None));
        assert_eq!(ct_stmt.columns[4].ty, SqlType::Uuid);
        assert_eq!(ct_stmt.columns[5].ty, SqlType::Array(Box::new(SqlType::Text)));
        assert_eq!(ct_stmt.columns[6].ty, SqlType::Array(Box::new(SqlType::Int4)));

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
        assert!(matches!(parsed[3].0, Statement::Begin(_)));
        assert!(matches!(parsed[4].0, Statement::Insert(_)));
        assert!(matches!(parsed[5].0, Statement::Select(_)));
        assert!(matches!(parsed[6].0, Statement::Commit { chain: false }));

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

    fn expr(sql: &str) -> Expr {
        parse_expr_sql(sql).unwrap()
    }

    /// Writes an expression with all its parentheses.
    fn shape(e: &Expr) -> String {
        match e {
            Expr::Literal(Literal::Int(n)) => n.to_string(),
            Expr::Column { name, .. } => name.clone(),
            Expr::BinaryOp { left, op, right } => format!("({} {op:?} {})", shape(left), shape(right)),
            Expr::UnaryOp { op, expr } => format!("({op:?} {})", shape(expr)),
            Expr::IsNull { expr, .. } => format!("({} IsNull)", shape(expr)),
            Expr::Cast { expr, ty } => format!("({} as {ty})", shape(expr)),
            Expr::Between { expr, low, high, .. } => format!("({} Between {} {})", shape(expr), shape(low), shape(high)),
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn operators_bind_as_in_postgresql() {
        for (sql, expected) in [
            ("a - b - c", "((a Sub b) Sub c)"),
            ("a + b * c ^ 2", "(a Add (b Mul (c Pow 2)))"),
            ("- a ^ 2", "((Neg a) Pow 2)"),
            ("-2", "-2"),
            ("-2::int", "(Neg (2 as integer))"),
            ("NOT a = b", "(Not (a Eq b))"),
            ("NOT a AND b OR c", "(((Not a) And b) Or c)"),
            ("a = b IS NULL", "((a Eq b) IsNull)"),
            ("a || b + c", "(a Concat (b Add c))"),
            ("a -> b = c", "((a JsonArrow b) Eq c)"),
            ("a BETWEEN 1 AND 2 AND b", "((a Between 1 2) And b)"),
            ("a + 1 BETWEEN b AND c + 1", "((a Add 1) Between b (c Add 1))"),
        ] {
            assert_eq!(shape(&expr(sql)), expected, "{sql}");
        }
        assert!(parse_expr_sql("a < b < c").is_err());
        assert!(parse_expr_sql("a = b = c").is_err());
    }

    #[test]
    fn set_operations_group_from_left_to_right_and_intersect_first() {
        let Statement::Select(s) = parse_sql("SELECT 1 UNION SELECT 2 INTERSECT SELECT 3 EXCEPT SELECT 4 LIMIT 1").unwrap()
        else {
            panic!()
        };
        assert_eq!(s.set_ops.iter().map(|o| o.op).collect::<Vec<_>>(), [SetOpKind::Union, SetOpKind::Except]);
        assert_eq!(s.set_ops[0].right.set_ops[0].op, SetOpKind::Intersect);
        assert!(s.limit.is_some());

        // The limit in parentheses belongs to the first query alone.
        let Statement::Select(s) = parse_sql("(SELECT a FROM t LIMIT 1) UNION ALL SELECT 2 LIMIT 5").unwrap() else {
            panic!()
        };
        assert!(matches!(&s.from, Some(TableFactor::Subquery { query, .. }) if query.limit.is_some()));
        assert_eq!(s.limit, Some(Expr::Literal(Literal::Int(5))));
        assert!(matches!(expr("((SELECT 1) + 2)"), Expr::BinaryOp { .. }));
        assert!(matches!(expr("((SELECT 1))"), Expr::ScalarSubquery(_)));
    }

    #[test]
    fn errors_name_the_place_and_deep_nesting_is_refused() {
        for (sql, message) in [
            ("SELECT FROM WHERE", "syntax error at or near \"WHERE\""),
            ("SELECT 1 +", "syntax error at end of input"),
            ("SELECT 1 2", "syntax error at or near \"2\""),
        ] {
            let error = parse_sql(sql).unwrap_err().to_string();
            assert!(error.contains(message), "{sql}: {error}");
        }
        for (open, close) in [("(", ")"), ("NOT ", ""), ("- ", ""), ("(SELECT ", ")")] {
            let sql = format!("SELECT {}1{}", open.repeat(100_000), close.repeat(100_000));
            assert!(parse_sql(&sql).is_err());
        }
    }

    #[test]
    fn splits_at_semicolons_outside_strings_of_all_kinds() {
        let script = "SELECT E'a\\';b'; SELECT $$x;y$$; SELECT 1 /* a /* ; */ ; */";
        assert_eq!(split_sql_statements(script).len(), 3);
        assert_eq!(split_sql_statements("SELECT 1; SELECT 'open").len(), 1);
    }
}
