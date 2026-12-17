pub mod ast;
pub mod lexer;
pub mod parser;

pub use ast::*;
pub use parser::parse_sql;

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
}
