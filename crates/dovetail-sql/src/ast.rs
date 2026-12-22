use dovetail_common::DataType;

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable(CreateTableStmt),
    DropTable {
        name: String,
        if_exists: bool,
    },
    AlterTable {
        name: String,
        op: AlterTableOp,
    },
    TruncateTable {
        name: String,
    },
    CreateIndex(CreateIndexStmt),
    DropIndex {
        name: String,
        if_exists: bool,
    },
    CreateView {
        name: String,
        or_replace: bool,
        query: Box<SelectStmt>,
    },
    DropView {
        name: String,
        if_exists: bool,
    },
    CreateTrigger(CreateTriggerStmt),
    DropTrigger {
        name: String,
        if_exists: bool,
    },
    Insert(InsertStmt),
    Update(UpdateStmt),
    Delete(DeleteStmt),
    Select(SelectStmt),
    Begin,
    Commit,
    Rollback,
    Savepoint(String),
    RollbackToSavepoint(String),
    ReleaseSavepoint(String),
    Checkpoint,
    Vacuum,
    VacuumInto(Expr),
    Analyze {
        table_name: Option<String>,
    },
    Explain(Box<Statement>),
    ExplainAnalyze(Box<Statement>),
    Show(ShowKind),
    DescribeTable(String),
    Pragma {
        name: String,
        arg: Option<String>,
    },
    Copy(CopyStmt),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ShowKind {
    Tables,
    Views,
    Indexes(Option<String>),
    Triggers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyDirection {
    From,
    To,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CopyStmt {
    pub table_name: String,
    pub columns: Option<Vec<String>>,
    pub direction: CopyDirection,
    pub path: String,
    pub delimiter: char,
    pub header: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterTableOp {
    AddColumn(SqlColumnDef),
    DropColumn(String),
    RenameTable(String),
    RenameColumn {
        old_name: String,
        new_name: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerTiming {
    Before,
    After,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEvent {
    Insert,
    Update,
    Delete,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTriggerStmt {
    pub name: String,
    pub if_not_exists: bool,
    pub timing: TriggerTiming,
    pub event: TriggerEvent,
    pub table_name: String,
    pub body_sqls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableStmt {
    pub name: String,
    pub if_not_exists: bool,
    pub temporary: bool,
    pub columns: Vec<SqlColumnDef>,
    pub primary_key_cols: Vec<String>,
    pub unique_groups: Vec<Vec<String>>,
    pub checks: Vec<String>,
    pub as_query: Option<Box<SelectStmt>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignKeyAction {
    Restrict,
    Cascade,
    SetNull,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SqlForeignKey {
    pub ref_table: String,
    pub ref_column: String,
    pub on_delete: ForeignKeyAction,
    pub on_update: ForeignKeyAction,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SqlColumnDef {
    pub name: String,
    pub data_type: DataType,
    /// Optional explicit narrow PostgreSQL type OID + byte width (e.g. INT2=(21,2),
    /// INT4=(23,4), FLOAT4=(700,4), OID=(26,4)) preserved in the on-disk catalog.
    pub pg_type_oid: Option<(i32, i16)>,
    pub nullable: bool,
    pub primary_key: bool,
    pub unique: bool,
    pub auto_increment: bool,
    pub default_val: Option<Literal>,
    pub foreign_key: Option<SqlForeignKey>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IndexMethod {
    BTree,
    Gin,
    Fts,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndexStmt {
    pub name: String,
    pub table_name: String,
    pub unique: bool,
    pub method: IndexMethod,
    pub target: IndexTarget,
    pub predicate_sql: Option<String>,
    pub predicate: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IndexTarget {
    Column(String),
    Columns(Vec<String>),
    JsonPathExpr { column: String, path: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Query(Box<SelectStmt>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum OnConflictAction {
    DoNothing,
    DoUpdate(Vec<(String, Expr)>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct OnConflictClause {
    pub target_columns: Vec<String>,
    pub action: OnConflictAction,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InsertStmt {
    pub table_name: String,
    pub columns: Option<Vec<String>>,
    pub source: InsertSource,
    pub or_replace: bool,
    pub on_conflict: Option<OnConflictClause>,
    pub returning: Option<Vec<SelectItem>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateStmt {
    pub table_name: String,
    pub alias: Option<String>,
    pub assignments: Vec<(String, Expr)>,
    pub from: Option<TableRef>,
    pub joins: Vec<JoinClause>,
    pub where_clause: Option<Expr>,
    pub returning: Option<Vec<SelectItem>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeleteStmt {
    pub table_name: String,
    pub alias: Option<String>,
    pub using: Option<TableRef>,
    pub joins: Vec<JoinClause>,
    pub where_clause: Option<Expr>,
    pub returning: Option<Vec<SelectItem>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CteDef {
    pub name: String,
    pub columns: Option<Vec<String>>,
    pub query: SelectStmt,
    pub recursive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOpKind {
    Union,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SetOperation {
    pub op: SetOpKind,
    pub all: bool,
    pub right: Box<SelectStmt>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectStmt {
    pub ctes: Vec<CteDef>,
    pub distinct: bool,
    pub distinct_on: Vec<Expr>,
    pub projection: Vec<SelectItem>,
    pub from: Option<TableRef>,
    pub joins: Vec<JoinClause>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub grouping_sets: Option<Vec<Vec<Expr>>>,
    pub having: Option<Expr>,
    pub set_op: Option<SetOperation>,
    pub order_by: Vec<OrderByExpr>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard,
    QualifiedWildcard(String),
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableFactor {
    Table {
        name: String,
        alias: Option<String>,
    },
    Subquery {
        query: Box<SelectStmt>,
        alias: String,
    },
    TableFunction {
        name: String,
        args: Vec<Expr>,
        alias: Option<String>,
        lateral: bool,
    },
}

pub type TableRef = TableFactor;

impl TableFactor {
    pub fn effective_name(&self) -> &str {
        match self {
            TableFactor::Table { name, alias } => alias.as_deref().unwrap_or(name),
            TableFactor::Subquery { alias, .. } => alias,
            TableFactor::TableFunction { name, alias, .. } => alias.as_deref().unwrap_or(name),
        }
    }

    pub fn table_name(&self) -> Option<&str> {
        match self {
            TableFactor::Table { name, .. } => Some(name.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JoinClause {
    pub join_type: JoinType,
    pub natural: bool,
    pub right: TableFactor,
    pub on: Option<Expr>,
    pub using_cols: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderByExpr {
    pub expr: Expr,
    pub desc: bool,
    /// `Some(true)` = `NULLS FIRST`, `Some(false)` = `NULLS LAST`, `None` = default (`ASC` -> first, `DESC` -> last).
    pub nulls_first: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowFrameBound {
    UnboundedPreceding,
    Preceding(usize),
    CurrentRow,
    Following(usize),
    UnboundedFollowing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowFrame {
    pub start: WindowFrameBound,
    pub end: WindowFrameBound,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowSpec {
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub frame: Option<WindowFrame>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    // Logical
    And,
    Or,
    // Comparisons
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    // Arithmetic
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    // PostgreSQL JSONB & String operators
    Concat,          // ||
    JsonArrow,       // ->
    JsonArrowText,   // ->>
    JsonHashArrow,   // #>
    JsonHashText,    // #>>
    JsonContains,    // @>
    JsonContainedBy, // <@
    JsonKeyExists,   // ?
    JsonAnyKey,      // ?|
    JsonAllKeys,     // ?&
    JsonDeletePath,  // #-
    JsonPathExists,  // @?
    JsonPathMatch,   // @@
    // Regex operators
    RegexMatch,      // ~
    RegexIMatch,     // ~*
    RegexNotMatch,   // !~
    RegexNotIMatch,  // !~*
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    Neg,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Literal),
    Param(usize),
    Column {
        table: Option<String>,
        name: String,
    },
    BinaryOp {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
    },
    UnaryOp {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<SelectStmt>,
        negated: bool,
    },
    Exists {
        subquery: Box<SelectStmt>,
        negated: bool,
    },
    ScalarSubquery(Box<SelectStmt>),
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
        case_insensitive: bool,
    },
    Cast {
        expr: Box<Expr>,
        data_type: DataType,
    },
    Function {
        name: String,
        args: Vec<Expr>,
        distinct: bool,
        filter: Option<Box<Expr>>,
        over: Option<WindowSpec>,
    },
    Case {
        operand: Option<Box<Expr>>,
        when_then: Vec<(Expr, Expr)>,
        else_expr: Option<Box<Expr>>,
    },
}

impl Expr {
    /// True if the expression refers to a column called `column`. Subqueries and window functions,
    /// which cannot occur in constraints and index predicates, always count.
    pub fn uses_column(&self, column: &str) -> bool {
        let uses = |e: &Expr| e.uses_column(column);
        match self {
            Expr::Literal(_) | Expr::Param(_) => false,
            Expr::Column { name, .. } => name.eq_ignore_ascii_case(column),
            Expr::BinaryOp { left, right, .. } => uses(left) || uses(right),
            Expr::UnaryOp { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
                uses(expr)
            }
            Expr::InList { expr, list, .. } => uses(expr) || list.iter().any(uses),
            Expr::Between { expr, low, high, .. } => uses(expr) || uses(low) || uses(high),
            Expr::Like { expr, pattern, .. } => uses(expr) || uses(pattern),
            Expr::Function { args, filter, over, .. } => {
                over.is_some() || args.iter().any(uses) || filter.as_deref().is_some_and(uses)
            }
            Expr::Case { operand, when_then, else_expr } => {
                operand.as_deref().is_some_and(uses)
                    || when_then.iter().any(|(when, then)| uses(when) || uses(then))
                    || else_expr.as_deref().is_some_and(uses)
            }
            Expr::InSubquery { .. } | Expr::Exists { .. } | Expr::ScalarSubquery(_) => true,
        }
    }
}
