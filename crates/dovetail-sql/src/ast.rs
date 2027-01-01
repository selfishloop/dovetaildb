use dovetail_common::stack;
use dovetail_common::unicode::Encoding;
use dovetail_common::SqlType;

/// Where in its statement something is, counted in tokens. It does not matter for equality.
#[derive(Debug, Clone, Copy)]
pub struct At(pub usize);

impl At {
    /// Not in the text.
    pub const NOWHERE: At = At(usize::MAX);
}

impl PartialEq for At {
    fn eq(&self, _: &At) -> bool {
        true
    }
}

/// `CREATE SEQUENCE` and `ALTER SEQUENCE`; what is `None` was not given.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SequenceOptions {
    pub ty: Option<SqlType>,
    pub start: Option<i64>,
    /// `RESTART [WITH n]`
    pub restart: Option<Option<i64>>,
    pub increment: Option<i64>,
    /// `Some(None)` is `NO MINVALUE`.
    pub min: Option<Option<i64>>,
    pub max: Option<Option<i64>>,
    pub cycle: Option<bool>,
    /// `OWNED BY table.column`, or `NONE`
    pub owner: Option<Option<(String, String)>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CommentTarget {
    Relation(String),
    Column { table: String, column: String },
    Constraint { name: String, table: String },
    Schema(String),
    Type(String),
}

/// What `ALTER TYPE` does with an enumeration.
#[derive(Debug, Clone, PartialEq)]
pub enum AlterTypeOp {
    /// `near` is the label that it comes before (`true`) or after.
    AddValue { label: String, if_not_exists: bool, near: Option<(bool, String)> },
    RenameValue { old: String, new: String },
    RenameTo(String),
    SetSchema(String),
    OwnerTo(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationKind {
    Index,
    View,
    Sequence,
}

/// Which rows `FETCH` and `MOVE` go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchDirection {
    /// So many rows, backward if negative
    Forward(i64),
    /// The row with this number, counted from the end if negative
    Absolute(i64),
    /// The row so far from the current one
    Relative(i64),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// `scroll` is `Some(false)` for `NO SCROLL`.
    DeclareCursor { name: String, hold: bool, scroll: Option<bool>, query: Box<Statement> },
    Fetch { name: String, direction: FetchDirection, is_move: bool },
    /// `types` may be fewer than the parameters.
    Prepare { name: String, types: Vec<SqlType>, statement: Box<Statement> },
    Execute { name: String, args: Vec<Expr> },
    /// `is_strong` if the lock keeps others from changing rows.
    LockTable { names: Vec<String>, is_strong: bool, nowait: bool },
    /// `None` for `ALL`
    SetConstraints { names: Option<Vec<String>>, deferred: bool },
    CreateExtension { name: String, if_not_exists: bool, schema: Option<String> },
    DropExtension { names: Vec<String>, if_exists: bool },
    CreateSchema { name: String, if_not_exists: bool },
    DropSchema { names: Vec<String>, if_exists: bool, cascade: bool },
    /// These two are for servers, which can have several databases.
    CreateDatabase { name: String },
    DropDatabase { name: String, if_exists: bool },
    /// `CREATE TYPE name AS ENUM (label, ..)`
    CreateType { name: String, labels: Vec<String> },
    AlterType { name: String, op: AlterTypeOp },
    DropType { names: Vec<String>, if_exists: bool, cascade: bool },
    CreateSequence { name: String, if_not_exists: bool, temporary: bool, options: SequenceOptions },
    AlterSequence { name: String, if_exists: bool, options: SequenceOptions },
    DropSequence { names: Vec<String>, if_exists: bool, cascade: bool },
    /// `ALTER INDEX`, `VIEW` or `SEQUENCE .. RENAME TO`
    Rename { kind: RelationKind, name: String, if_exists: bool, new_name: String },
    Comment { target: CommentTarget, text: Option<String> },
    CreateTable(CreateTableStmt),
    DropTable { names: Vec<String>, if_exists: bool, cascade: bool },
    AlterTable { name: String, if_exists: bool, ops: Vec<AlterTableOp> },
    /// `ALTER MATERIALIZED VIEW`
    AlterMaterialized { name: String, if_exists: bool, ops: Vec<AlterTableOp> },
    DropMaterialized { names: Vec<String>, if_exists: bool, cascade: bool },
    /// `REFRESH MATERIALIZED VIEW`
    Refresh { name: String, concurrently: bool, with_data: bool },
    /// `REINDEX INDEX` or `REINDEX TABLE`
    Reindex { is_index: bool, name: String },
    TruncateTable { names: Vec<String>, restart_identity: bool, cascade: bool },
    CreateIndex(CreateIndexStmt),
    DropIndex { names: Vec<String>, if_exists: bool },
    CreateView { name: String, or_replace: bool, columns: Vec<String>, query: Box<SelectStmt>, sql: String, check: Option<CheckOption> },
    DropView { names: Vec<String>, if_exists: bool, cascade: bool },
    CreateTrigger(CreateTriggerStmt),
    DropTrigger { name: String, table: Option<String>, if_exists: bool },
    Insert(InsertStmt),
    Update(UpdateStmt),
    Delete(DeleteStmt),
    Merge(Box<MergeStmt>),
    Select(SelectStmt),
    Begin(TransactionModes),
    /// `chain` starts the next transaction.
    Commit { chain: bool },
    Rollback { chain: bool },
    Savepoint(String),
    RollbackToSavepoint(String),
    ReleaseSavepoint(String),
    Checkpoint,
    /// The tables are only checked: the whole file is cleaned up.
    Vacuum(Vec<String>),
    VacuumInto(Expr),
    Analyze { table_name: Option<String> },
    Explain(Box<ExplainStmt>),
    Show(ShowKind),
    /// `value` is `None` for DEFAULT.
    Set { name: String, value: Option<String>, local: bool },
    /// `SET TRANSACTION`, or for all later ones if `session`
    SetTransaction { modes: TransactionModes, session: bool },
    /// One setting or all
    Reset(Option<String>),
    /// `all` for all settings
    ShowSetting(String),
    DiscardAll,
    /// Forgets one prepared statement or all of them.
    Deallocate(Option<String>),
    /// `CLOSE` for one cursor or `ALL`
    CloseCursor(Option<String>),
    Listen(String),
    /// `None` for all channels.
    Unlisten(Option<String>),
    Notify { channel: String, payload: Option<String> },
    DescribeTable(String),
    Pragma { name: String, arg: Option<String> },
    Copy(CopyStmt),
}

#[derive(Debug, Clone, PartialEq, Eq)]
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
pub enum CopySource {
    Table { name: String, columns: Option<Vec<String>> },
    Query(Box<SelectStmt>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CopyStmt {
    pub source: CopySource,
    pub direction: CopyDirection,
    /// A file on the server, or `None` for `STDIN` and `STDOUT`.
    pub path: Option<String>,
    pub csv: bool,
    pub delimiter: char,
    pub header: bool,
    /// The text that stands for NULL.
    pub null: String,
    /// `None` for that of the client.
    pub encoding: Option<Encoding>,
}

/// An expression that is kept in the catalog as SQL text.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredExpr {
    pub expr: Expr,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterTableOp {
    AddColumn { column: SqlColumnDef, constraints: Vec<TableConstraint>, if_not_exists: bool },
    DropColumn { name: String, if_exists: bool, cascade: bool },
    RenameTable(String),
    RenameColumn { old_name: String, new_name: String },
    RenameConstraint { old_name: String, new_name: String },
    SetDefault { column: String, default: Option<StoredExpr> },
    SetNullable { column: String, nullable: bool },
    SetType { column: String, ty: SqlType, using: Option<Expr> },
    AddConstraint(TableConstraint),
    ValidateConstraint(String),
    /// `ALTER CONSTRAINT name [NOT] DEFERRABLE ..`
    AlterConstraint { name: String, flags: ConstraintFlags },
    DropConstraint { name: String, if_exists: bool, cascade: bool },
    AddIdentity { column: String, always: bool, options: SequenceOptions },
    /// `SET GENERATED ..` and options of the sequence
    SetIdentity { column: String, always: Option<bool>, options: SequenceOptions },
    DropIdentity { column: String, if_exists: bool },
    SetSchema(String),
    SetTrigger { which: TriggerChoice, firing: TriggerFiring },
    OwnerTo(String),
    /// Something that only changes how PostgreSQL stores or plans, for a column if one is given.
    Nothing { column: Option<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum TriggerChoice {
    Name(String),
    /// Those that users have made.
    User,
    /// Also those of foreign keys.
    All,
}

/// When a trigger runs, with the letters of `pg_trigger.tgenabled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum TriggerFiring {
    #[default]
    Usual = b'O',
    Always = b'A',
    /// Only where changes of another server are applied, which is never.
    Replica = b'R',
    Never = b'D',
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
    /// Each at most once.
    pub events: Vec<TriggerEvent>,
    /// `UPDATE OF` these. Empty for all.
    pub columns: Vec<String>,
    pub table_name: String,
    /// The condition of WHEN
    pub condition: Option<String>,
    pub body_sqls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableStmt {
    pub name: String,
    pub if_not_exists: bool,
    pub temporary: bool,
    pub columns: Vec<SqlColumnDef>,
    pub constraints: Vec<TableConstraint>,
    pub like: Vec<LikeClause>,
    /// `ON COMMIT DROP`
    pub drop_on_commit: bool,
    /// `CREATE TABLE name [(column, ..)] AS query [WITH NO DATA]`
    pub as_query: Option<Box<SelectStmt>>,
    pub as_columns: Vec<String>,
    pub with_data: bool,
    /// The text of the query, if it is `CREATE MATERIALIZED VIEW`.
    pub materialized: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignKeyAction {
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableConstraint {
    pub name: Option<String>,
    pub kind: ConstraintKind,
    pub flags: ConstraintFlags,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConstraintFlags {
    /// `DEFERRABLE`: it can wait for the end of the transaction.
    pub deferrable: bool,
    /// `INITIALLY DEFERRED`: it waits unless `SET CONSTRAINTS` says something else.
    pub deferred: bool,
    /// `NOT VALID`: the rows that were there before it have not been checked.
    pub not_valid: bool,
    /// `NO INHERIT`, which means nothing as long as no table can have children.
    pub no_inherit: bool,
    /// `DISABLE TRIGGER ALL` for the table of a foreign key: its rows are not checked.
    pub child_off: bool,
    /// The same for the table that it refers to: changes there have no effect here.
    pub parent_off: bool,
}

impl CreateTableStmt {
    /// A table without a name and columns, to be completed.
    pub fn new() -> CreateTableStmt {
        CreateTableStmt {
            name: String::new(),
            if_not_exists: false,
            temporary: false,
            columns: vec![],
            constraints: vec![],
            like: vec![],
            drop_on_commit: false,
            as_query: None,
            as_columns: vec![],
            materialized: None,
            with_data: true,
        }
    }
}

impl Default for CreateTableStmt {
    fn default() -> Self {
        CreateTableStmt::new()
    }
}

/// `LIKE table [INCLUDING ..]` in `CREATE TABLE`
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LikeClause {
    pub table: String,
    /// The number of columns before it.
    pub at: usize,
    pub defaults: bool,
    pub generated: bool,
    pub identity: bool,
    pub constraints: bool,
    pub indexes: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConstraintKind {
    PrimaryKey(Vec<String>),
    Unique { columns: Vec<String>, nulls_not_distinct: bool },
    Check(StoredExpr),
    ForeignKey {
        columns: Vec<String>,
        ref_table: String,
        /// Empty for the primary key.
        ref_columns: Vec<String>,
        on_delete: ForeignKeyAction,
        on_update: ForeignKeyAction,
    },
}

/// A column. Its constraints are among those of the table.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlColumnDef {
    pub name: String,
    pub ty: SqlType,
    pub nullable: bool,
    /// `SERIAL`, `AUTOINCREMENT` or `GENERATED .. AS IDENTITY`
    pub auto_increment: bool,
    /// `GENERATED ALWAYS AS IDENTITY`, which refuses values.
    pub identity_always: bool,
    /// `GENERATED .. AS IDENTITY`
    pub identity: Option<SequenceOptions>,
    pub default: Option<StoredExpr>,
    /// `GENERATED ALWAYS AS (expr) STORED`
    pub generated: Option<StoredExpr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexMethod {
    BTree,
    /// Made like the ones above, which can do all that these can.
    Hash,
    Gin,
    Fts,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndexStmt {
    /// `None` lets the engine choose the name.
    pub name: Option<String>,
    pub if_not_exists: bool,
    pub table_name: String,
    pub unique: bool,
    pub method: IndexMethod,
    pub nulls_not_distinct: bool,
    pub target: IndexTarget,
    /// The order of every key column like in `pg_index.indoption`: 1 for DESC, 2 for NULLS FIRST.
    /// Empty if all have the usual one.
    pub orders: Vec<u8>,
    /// The columns of `INCLUDE`, which are not part of the key.
    pub include: Vec<String>,
    pub predicate: Option<StoredExpr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IndexTarget {
    Items(Vec<IndexItem>),
    JsonPathExpr { column: String, path: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum IndexItem {
    Column(String),
    Expression(StoredExpr),
}

impl IndexTarget {
    pub fn columns(names: Vec<String>) -> IndexTarget {
        IndexTarget::Items(names.into_iter().map(IndexItem::Column).collect())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    /// Values may be [`Expr::Default`].
    Values(Vec<Vec<Expr>>),
    Query(Box<SelectStmt>),
    DefaultValues,
}

/// `column = value`, or `(column, ..) = row`
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    pub columns: Vec<String>,
    pub value: Expr,
}

#[derive(Debug, Clone, PartialEq)]
pub enum OnConflictAction {
    DoNothing,
    DoUpdate { assignments: Vec<Assignment>, where_clause: Option<Expr> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct OnConflictClause {
    pub target_columns: Vec<String>,
    /// Those of an index on expressions.
    pub target_expressions: Vec<Expr>,
    pub target_where: Option<Expr>,
    pub target_constraint: Option<String>,
    pub action: OnConflictAction,
}

/// Which conditions the rows written through a view must meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOption {
    /// That of the view itself.
    Local,
    /// Those of the views below it as well.
    Cascaded,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InsertStmt {
    pub ctes: Vec<CteDef>,
    pub table_name: String,
    pub alias: Option<String>,
    pub columns: Option<Vec<String>>,
    pub source: InsertSource,
    pub or_replace: bool,
    /// `OVERRIDING SYSTEM VALUE`
    pub overriding: bool,
    pub on_conflict: Option<OnConflictClause>,
    pub returning: Option<Vec<SelectItem>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateStmt {
    pub ctes: Vec<CteDef>,
    pub table_name: String,
    pub alias: Option<String>,
    pub assignments: Vec<Assignment>,
    pub from: Option<TableRef>,
    pub joins: Vec<JoinClause>,
    pub where_clause: Option<Expr>,
    pub returning: Option<Vec<SelectItem>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeleteStmt {
    pub ctes: Vec<CteDef>,
    pub table_name: String,
    pub alias: Option<String>,
    pub using: Option<TableRef>,
    pub joins: Vec<JoinClause>,
    pub where_clause: Option<Expr>,
    pub returning: Option<Vec<SelectItem>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergeStmt {
    pub ctes: Vec<CteDef>,
    pub table_name: String,
    pub alias: Option<String>,
    pub source: TableRef,
    pub on: Expr,
    pub clauses: Vec<MergeClause>,
    pub returning: Option<Vec<SelectItem>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergeClause {
    pub when: MergeWhen,
    pub condition: Option<Expr>,
    pub action: MergeAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeWhen {
    Matched,
    NotMatchedByTarget,
    NotMatchedBySource,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MergeAction {
    Nothing,
    Update(Vec<Assignment>),
    Delete,
    Insert {
        columns: Option<Vec<String>>,
        overriding: bool,
        /// `None` for `DEFAULT VALUES`
        values: Option<Vec<Expr>>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CteDef {
    pub name: String,
    pub columns: Vec<String>,
    /// Empty if there is a `change`.
    pub query: SelectStmt,
    /// An INSERT, UPDATE, DELETE or MERGE, whose RETURNING gives the rows.
    pub change: Option<Box<Statement>>,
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

/// What `BEGIN` and `SET TRANSACTION` say about a transaction.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TransactionModes {
    pub read_only: Option<bool>,
    /// The name of the level in small letters.
    pub isolation: Option<&'static str>,
    /// Whether it was `START TRANSACTION`, which only matters for the tag.
    pub is_start: bool,
}

/// From the weakest to the strongest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RowLock {
    KeyShare,
    Share,
    NoKeyUpdate,
    Update,
}

/// What to do about a row that somebody else has locked. The last one wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockWait {
    Block,
    SkipLocked,
    NoWait,
}

/// `FOR UPDATE OF .. NOWAIT` and its like
#[derive(Debug, Clone, PartialEq)]
pub struct LockClause {
    pub lock: RowLock,
    /// No names stand for all tables.
    pub of: Vec<String>,
    pub wait: LockWait,
}

impl RowLock {
    pub fn sql(self) -> &'static str {
        match self {
            RowLock::KeyShare => "FOR KEY SHARE",
            RowLock::Share => "FOR SHARE",
            RowLock::NoKeyUpdate => "FOR NO KEY UPDATE",
            RowLock::Update => "FOR UPDATE",
        }
    }
}

/// A query. `set_ops` are applied from left to right to the rows of the SELECT; `order_by`, `limit` and
/// `offset` then apply to the combined rows.
#[derive(Debug, PartialEq, Default)]
pub struct SelectStmt {
    pub ctes: Vec<CteDef>,
    pub distinct: bool,
    pub distinct_on: Vec<Expr>,
    pub projection: Vec<SelectItem>,
    /// The rows of `VALUES (..), (..)`, instead of all other parts of a SELECT.
    pub values: Vec<Vec<Expr>>,
    pub from: Option<TableRef>,
    pub joins: Vec<JoinClause>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub grouping_sets: Option<Vec<Vec<Expr>>>,
    pub having: Option<Expr>,
    pub windows: Vec<(String, WindowSpec)>,
    pub set_ops: Vec<SetOperation>,
    pub order_by: Vec<OrderByExpr>,
    pub limit: Option<Expr>,
    /// `FETCH FIRST n ROWS WITH TIES`
    pub with_ties: bool,
    pub offset: Option<Expr>,
    pub locks: Vec<LockClause>,
}

/// By hand, because it calls itself and must not use up the stack.
impl Clone for SelectStmt {
    fn clone(&self) -> Self {
        if stack::is_low() {
            return stack::grow(|| self.clone());
        }
        SelectStmt {
            ctes: self.ctes.clone(),
            distinct: self.distinct.clone(),
            distinct_on: self.distinct_on.clone(),
            projection: self.projection.clone(),
            values: self.values.clone(),
            from: self.from.clone(),
            joins: self.joins.clone(),
            where_clause: self.where_clause.clone(),
            group_by: self.group_by.clone(),
            grouping_sets: self.grouping_sets.clone(),
            having: self.having.clone(),
            windows: self.windows.clone(),
            set_ops: self.set_ops.clone(),
            order_by: self.order_by.clone(),
            limit: self.limit.clone(),
            with_ties: self.with_ties.clone(),
            offset: self.offset.clone(),
            locks: self.locks.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard(At),
    QualifiedWildcard(String, At),
    Expr { expr: Expr, alias: Option<String> },
}

/// `[AS] name [(column, ..)]`
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TableAlias {
    pub name: Option<String>,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableFactor {
    Table {
        name: String,
        alias: TableAlias,
        /// The first part of the name.
        at: At,
    },
    Subquery {
        query: Box<SelectStmt>,
        alias: TableAlias,
        lateral: bool,
    },
    /// `name(args) [WITH ORDINALITY]`, or several in `ROWS FROM (..)`
    Functions {
        calls: Vec<(String, Vec<Expr>)>,
        ordinality: bool,
        alias: TableAlias,
        /// `AS alias(column type, ..)`
        column_types: Vec<SqlType>,
    },
    /// `(a JOIN b ON ..)`
    Nested {
        from: Box<TableFactor>,
        joins: Vec<JoinClause>,
        alias: TableAlias,
    },
}

pub type TableRef = TableFactor;

impl TableFactor {
    pub fn alias(&self) -> &TableAlias {
        match self {
            TableFactor::Table { alias, .. }
            | TableFactor::Subquery { alias, .. }
            | TableFactor::Functions { alias, .. }
            | TableFactor::Nested { alias, .. } => alias,
        }
    }

    /// The name for its columns, without a schema.
    pub fn effective_name(&self) -> &str {
        match (self, &self.alias().name) {
            (_, Some(alias)) => alias,
            (TableFactor::Table { name, .. }, None) => name.rsplit('.').next().unwrap_or(name),
            (TableFactor::Functions { calls, .. }, None) => &calls[0].0,
            _ => "",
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
    pub nulls_first: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WindowFrameBound {
    UnboundedPreceding,
    Preceding(Expr),
    CurrentRow,
    Following(Expr),
    UnboundedFollowing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameUnits {
    Rows,
    Range,
    Groups,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameExclude {
    Nothing,
    CurrentRow,
    Group,
    Ties,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    pub units: FrameUnits,
    pub start: WindowFrameBound,
    pub end: WindowFrameBound,
    pub exclude: FrameExclude,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct WindowSpec {
    /// The window of the WINDOW clause that this one is based on.
    pub base: Option<String>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub frame: Option<WindowFrame>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Null,
    Bool(bool),
    Int(i64),
    /// A number that is not an `i64`, as written.
    Number(String),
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
    Follows,         // <->
    // Regex operators
    RegexMatch,      // ~
    RegexIMatch,     // ~*
    RegexNotMatch,   // !~
    RegexNotIMatch,  // !~*
    Pow,             // ^
    BitAnd,          // &
    BitOr,           // |
    BitXor,          // #
    ShiftLeft,       // <<
    ShiftRight,      // >>
    Overlap,         // &&
    Like,            // ~~
    NotLike,         // !~~
    ILike,           // ~~*
    NotILike,        // !~~*
    StartsWith,      // ^@
    IsDistinct,      // IS DISTINCT FROM
    IsNotDistinct,   // IS NOT DISTINCT FROM
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    Neg,
    Plus,
    /// `~`
    BitNot,
    /// `@`
    Abs,
    /// `|/`
    Sqrt,
    /// `||/`
    Cbrt,
    /// `!!`
    QueryNot,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FunctionCall {
    pub name: String,
    pub args: Vec<Expr>,
    /// `count(*)`
    pub star: bool,
    pub distinct: bool,
    /// The last argument is an array that holds the remaining ones.
    pub variadic: bool,
    pub order_by: Vec<OrderByExpr>,
    /// `order_by` comes from `WITHIN GROUP (ORDER BY ..)`.
    pub within_group: bool,
    pub filter: Option<Expr>,
    pub over: Option<WindowSpec>,
}

/// The name of a table that stands for a query which must have one column.
pub const ONE_COLUMN: &str = "__one_column";

/// `JSON_OBJECT`, `JSON_VALUE` and the like, which have words of their own between their arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonExpr {
    pub kind: JsonKind,
    pub args: Vec<Expr>,
    pub returning: Option<SqlType>,
}

impl JsonExpr {
    /// Instead of the names of variables, if the argument is an object that has all of them.
    pub const ALL_VARIABLES: &'static str = "*";
}

/// The searches have a document, a path and the values of the variables `names` as arguments.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonKind {
    /// Keys and values take turns. With `strict` those that are NULL are left out.
    Object { strict: bool, unique: bool },
    Array { strict: bool },
    /// The argument is a call of `json_agg` or one of its relatives. This is the name for the result.
    Aggregate(&'static str),
    Scalar,
    Serialize,
    /// `JSON(text)` and `text FORMAT JSON`
    Parse { unique: bool },
    /// Anything that can be searched, as `jsonb`.
    Document,
    Exists { names: Vec<String>, on_error: JsonChoice },
    Value { names: Vec<String>, on_empty: JsonChoice, on_error: JsonChoice },
    Query { names: Vec<String>, wrapper: JsonWrapper, omit_quotes: bool, on_empty: JsonChoice, on_error: JsonChoice },
}

/// What a search gives if it finds nothing or fails.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum JsonChoice {
    #[default]
    Null,
    Error,
    Bool(bool),
    Array,
    Object,
    Default(Expr),
}

/// If `JSON_QUERY` puts an array around what it finds.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum JsonWrapper {
    #[default]
    Without,
    /// Unless it is one value.
    Conditional,
    Always,
}

#[derive(Debug, PartialEq)]
pub enum Expr {
    Literal(Literal),
    Param(usize),
    /// `at` is the last part of the name.
    Column { table: Option<String>, name: String, at: At },
    BinaryOp { left: Box<Expr>, op: BinaryOp, right: Box<Expr> },
    UnaryOp { op: UnaryOp, expr: Box<Expr> },
    IsNull { expr: Box<Expr>, negated: bool },
    /// `IS [NOT] TRUE`, `FALSE` or `UNKNOWN`
    IsBool { expr: Box<Expr>, value: Option<bool>, negated: bool },
    InList { expr: Box<Expr>, list: Vec<Expr>, negated: bool },
    InSubquery { expr: Box<Expr>, subquery: Box<SelectStmt>, negated: bool },
    /// `expr op ANY(array)`, or `ALL`
    Quantified { expr: Box<Expr>, op: BinaryOp, array: Box<Expr>, all: bool },
    QuantifiedSubquery { expr: Box<Expr>, op: BinaryOp, subquery: Box<SelectStmt>, all: bool },
    Exists(Box<SelectStmt>),
    ScalarSubquery(Box<SelectStmt>),
    ArraySubquery(Box<SelectStmt>),
    Between { expr: Box<Expr>, low: Box<Expr>, high: Box<Expr>, negated: bool, symmetric: bool },
    Like { expr: Box<Expr>, pattern: Box<Expr>, escape: Option<Box<Expr>>, negated: bool, case_insensitive: bool },
    Cast { expr: Box<Expr>, ty: SqlType },
    Function(Box<FunctionCall>),
    Case { operand: Option<Box<Expr>>, when_then: Vec<(Expr, Expr)>, else_expr: Option<Box<Expr>> },
    Array(Vec<Expr>),
    Row(Vec<Expr>),
    Subscript { expr: Box<Expr>, index: Box<Expr> },
    Slice { expr: Box<Expr>, low: Option<Box<Expr>>, high: Option<Box<Expr>> },
    /// `(row).field`
    Field { expr: Box<Expr>, name: String },
    Collate { expr: Box<Expr>, collation: String },
    Json(Box<JsonExpr>),
    /// `DEFAULT` in place of a value
    Default,
}

/// By hand, because it calls itself and must not use up the stack.
impl Clone for Expr {
    fn clone(&self) -> Self {
        if stack::is_low() {
            return stack::grow(|| self.clone());
        }
        match self {
            Expr::Literal(a) => Expr::Literal(a.clone()),
            Expr::Param(a) => Expr::Param(a.clone()),
            Expr::Column { table, name, at } => Expr::Column { table: table.clone(), name: name.clone(), at: at.clone() },
            Expr::BinaryOp { left, op, right } => Expr::BinaryOp { left: left.clone(), op: op.clone(), right: right.clone() },
            Expr::UnaryOp { op, expr } => Expr::UnaryOp { op: op.clone(), expr: expr.clone() },
            Expr::IsNull { expr, negated } => Expr::IsNull { expr: expr.clone(), negated: negated.clone() },
            Expr::IsBool { expr, value, negated } => Expr::IsBool { expr: expr.clone(), value: value.clone(), negated: negated.clone() },
            Expr::InList { expr, list, negated } => Expr::InList { expr: expr.clone(), list: list.clone(), negated: negated.clone() },
            Expr::InSubquery { expr, subquery, negated } => Expr::InSubquery { expr: expr.clone(), subquery: subquery.clone(), negated: negated.clone() },
            Expr::Quantified { expr, op, array, all } => Expr::Quantified { expr: expr.clone(), op: op.clone(), array: array.clone(), all: all.clone() },
            Expr::QuantifiedSubquery { expr, op, subquery, all } => Expr::QuantifiedSubquery { expr: expr.clone(), op: op.clone(), subquery: subquery.clone(), all: all.clone() },
            Expr::Exists(a) => Expr::Exists(a.clone()),
            Expr::ScalarSubquery(a) => Expr::ScalarSubquery(a.clone()),
            Expr::ArraySubquery(a) => Expr::ArraySubquery(a.clone()),
            Expr::Between { expr, low, high, negated, symmetric } => Expr::Between { expr: expr.clone(), low: low.clone(), high: high.clone(), negated: negated.clone(), symmetric: symmetric.clone() },
            Expr::Like { expr, pattern, escape, negated, case_insensitive } => Expr::Like { expr: expr.clone(), pattern: pattern.clone(), escape: escape.clone(), negated: negated.clone(), case_insensitive: case_insensitive.clone() },
            Expr::Cast { expr, ty } => Expr::Cast { expr: expr.clone(), ty: ty.clone() },
            Expr::Function(a) => Expr::Function(a.clone()),
            Expr::Case { operand, when_then, else_expr } => Expr::Case { operand: operand.clone(), when_then: when_then.clone(), else_expr: else_expr.clone() },
            Expr::Array(a) => Expr::Array(a.clone()),
            Expr::Row(a) => Expr::Row(a.clone()),
            Expr::Subscript { expr, index } => Expr::Subscript { expr: expr.clone(), index: index.clone() },
            Expr::Slice { expr, low, high } => Expr::Slice { expr: expr.clone(), low: low.clone(), high: high.clone() },
            Expr::Field { expr, name } => Expr::Field { expr: expr.clone(), name: name.clone() },
            Expr::Collate { expr, collation } => Expr::Collate { expr: expr.clone(), collation: collation.clone() },
            Expr::Json(a) => Expr::Json(a.clone()),
            Expr::Default => Expr::Default,
        }
    }
}

impl Expr {
    pub fn call(name: &str, args: Vec<Expr>) -> Expr {
        Expr::Function(Box::new(FunctionCall { name: name.into(), args, ..FunctionCall::default() }))
    }

    /// Calls `f` for the expressions directly inside this one, but not for those of its subqueries.
    pub fn for_each_child<'a>(&'a self, f: &mut dyn FnMut(&'a Expr)) {
        match self {
            Expr::Literal(_) | Expr::Param(_) | Expr::Column { .. } | Expr::Default => {}
            Expr::Exists(_) | Expr::ScalarSubquery(_) | Expr::ArraySubquery(_) => {}
            Expr::BinaryOp { left, right, .. } => {
                f(left);
                f(right);
            }
            Expr::UnaryOp { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Field { expr, .. }
            | Expr::Collate { expr, .. }
            | Expr::InSubquery { expr, .. }
            | Expr::QuantifiedSubquery { expr, .. } => f(expr),
            Expr::InList { expr, list, .. } => {
                f(expr);
                list.iter().for_each(f);
            }
            Expr::Quantified { expr, array, .. } => {
                f(expr);
                f(array);
            }
            Expr::Between { expr, low, high, .. } => {
                f(expr);
                f(low);
                f(high);
            }
            Expr::Like { expr, pattern, escape, .. } => {
                f(expr);
                f(pattern);
                escape.iter().for_each(|e| f(e));
            }
            Expr::Function(call) => {
                call.args.iter().for_each(&mut *f);
                call.order_by.iter().for_each(|o| f(&o.expr));
                call.filter.iter().for_each(&mut *f);
                if let Some(over) = &call.over {
                    over.partition_by.iter().for_each(&mut *f);
                    over.order_by.iter().for_each(|o| f(&o.expr));
                }
            }
            Expr::Case { operand, when_then, else_expr } => {
                operand.iter().for_each(|e| f(e));
                for (when, then) in when_then {
                    f(when);
                    f(then);
                }
                else_expr.iter().for_each(|e| f(e));
            }
            Expr::Array(items) | Expr::Row(items) => items.iter().for_each(f),
            Expr::Json(json) => {
                json.args.iter().for_each(&mut *f);
                if let JsonKind::Value { on_empty, on_error, .. } | JsonKind::Query { on_empty, on_error, .. } = &json.kind {
                    for choice in [on_empty, on_error] {
                        if let JsonChoice::Default(e) = choice {
                            f(e);
                        }
                    }
                }
            }
            Expr::Subscript { expr, index } => {
                f(expr);
                f(index);
            }
            Expr::Slice { expr, low, high } => {
                f(expr);
                low.iter().chain(high).for_each(|e| f(e));
            }
        }
    }

    pub fn subquery(&self) -> Option<&SelectStmt> {
        match self {
            Expr::Exists(q) | Expr::ScalarSubquery(q) | Expr::ArraySubquery(q) => Some(q),
            Expr::InSubquery { subquery, .. } | Expr::QuantifiedSubquery { subquery, .. } => Some(subquery),
            _ => None,
        }
    }

    /// True if the expression refers to a column called `column`. Subqueries and window functions,
    /// which cannot occur in constraints and index predicates, always count.
    pub fn uses_column(&self, column: &str) -> bool {
        if stack::is_low() {
            return stack::grow(|| self.uses_column(column));
        }
        let mut found = match self {
            Expr::Column { name, .. } => name.eq_ignore_ascii_case(column),
            Expr::Function(call) => call.over.is_some(),
            _ => self.subquery().is_some(),
        };
        self.for_each_child(&mut |e| found |= e.uses_column(column));
        found
    }
}

impl Statement {
    /// If `PREPARE` takes it.
    pub fn is_preparable(&self) -> bool {
        matches!(self, Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_))
    }

    /// What the server answers when the statement is done. `count` is the number of rows.
    pub fn command_tag(&self, count: u64) -> String {
        use Statement::*;
        let name = match self {
            Insert(_) => return format!("INSERT 0 {count}"),
            Update(_) => return format!("UPDATE {count}"),
            Delete(_) => return format!("DELETE {count}"),
            Merge(_) => return format!("MERGE {count}"),
            Select(_) => return format!("SELECT {count}"),
            Copy(_) => return format!("COPY {count}"),
            CreateTable(stmt) if stmt.as_query.is_some() && stmt.with_data => return format!("SELECT {count}"),
            CreateTable(stmt) if stmt.materialized.is_some() => "CREATE MATERIALIZED VIEW",
            CreateTable(stmt) if stmt.as_query.is_some() => "CREATE TABLE AS",
            CreateTable(_) => "CREATE TABLE",
            CreateSchema { .. } => "CREATE SCHEMA",
            DropSchema { .. } => "DROP SCHEMA",
            CreateDatabase { .. } => "CREATE DATABASE",
            DropDatabase { .. } => "DROP DATABASE",
            CreateType { .. } => "CREATE TYPE",
            AlterType { .. } => "ALTER TYPE",
            DropType { .. } => "DROP TYPE",
            CreateSequence { .. } => "CREATE SEQUENCE",
            AlterSequence { .. } | Rename { kind: RelationKind::Sequence, .. } => "ALTER SEQUENCE",
            DropSequence { .. } => "DROP SEQUENCE",
            Rename { kind: RelationKind::Index, .. } => "ALTER INDEX",
            Rename { kind: RelationKind::View, .. } => "ALTER VIEW",
            Comment { .. } => "COMMENT",
            DropTable { .. } => "DROP TABLE",
            AlterTable { .. } => "ALTER TABLE",
            AlterMaterialized { .. } => "ALTER MATERIALIZED VIEW",
            DropMaterialized { .. } => "DROP MATERIALIZED VIEW",
            Refresh { .. } => "REFRESH MATERIALIZED VIEW",
            Reindex { .. } => "REINDEX",
            TruncateTable { .. } => "TRUNCATE TABLE",
            CreateIndex(_) => "CREATE INDEX",
            DropIndex { .. } => "DROP INDEX",
            CreateView { .. } => "CREATE VIEW",
            DropView { .. } => "DROP VIEW",
            CreateTrigger(_) => "CREATE TRIGGER",
            DropTrigger { .. } => "DROP TRIGGER",
            Begin(modes) if modes.is_start => "START TRANSACTION",
            Begin(_) => "BEGIN",
            Commit { .. } => "COMMIT",
            Rollback { .. } | RollbackToSavepoint(_) => "ROLLBACK",
            Savepoint(_) => "SAVEPOINT",
            ReleaseSavepoint(_) => "RELEASE",
            Checkpoint => "CHECKPOINT",
            Vacuum(_) | VacuumInto(_) => "VACUUM",
            Analyze { .. } => "ANALYZE",
            Explain(_) => "EXPLAIN",
            Set { .. } | SetTransaction { .. } => "SET",
            Reset(_) => "RESET",
            Show(_) | ShowSetting(_) | DescribeTable(_) | Pragma { .. } => "SHOW",
            DiscardAll => "DISCARD ALL",
            Deallocate(None) => "DEALLOCATE ALL",
            Deallocate(_) => "DEALLOCATE",
            CloseCursor(None) => "CLOSE CURSOR ALL",
            CloseCursor(_) => "CLOSE CURSOR",
            Listen(_) => "LISTEN",
            Unlisten(_) => "UNLISTEN",
            Notify { .. } => "NOTIFY",
            DeclareCursor { .. } => "DECLARE CURSOR",
            Fetch { is_move, .. } => return format!("{} {count}", if *is_move { "MOVE" } else { "FETCH" }),
            LockTable { .. } => "LOCK TABLE",
            Prepare { .. } => "PREPARE",
            Execute { .. } => "EXECUTE",
            SetConstraints { .. } => "SET CONSTRAINTS",
            CreateExtension { .. } => "CREATE EXTENSION",
            DropExtension { .. } => "DROP EXTENSION",
        };
        name.to_owned()
    }
}

/// `EXPLAIN` with its options.
#[derive(Debug, Clone, PartialEq)]
pub struct ExplainStmt {
    pub statement: Statement,
    /// Run it and show what the steps did.
    pub analyze: bool,
    pub verbose: bool,
    pub costs: bool,
    pub timing: bool,
    /// Show how long it took to plan and to run it.
    pub summary: bool,
    pub json: bool,
}
