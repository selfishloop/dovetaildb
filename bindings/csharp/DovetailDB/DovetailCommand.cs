using System.Data;
using System.Data.Common;
using System.Diagnostics.CodeAnalysis;

namespace DovetailDB;

/// <summary>
/// One or more statements. Outside of a transaction each statement is one of its own. A command keeps its
/// prepared statements, so running the same one again with other values is faster than making a new one.
/// </summary>
public sealed class DovetailCommand : DbCommand
{
    private string text = "";
    private DovetailConnection? connection;
    private volatile DovetailDataReader? reader;
    private volatile bool isCanceled;
    private List<PreparedText>? prepared;
    /// <summary>The names and types of the parameters that `prepared` was made for.</summary>
    private string preparedFor = "";
    private int? timeout;

    internal sealed record PreparedText(StatementHandle Handle, SqlText Text);

    public DovetailCommand() { }
    public DovetailCommand(string? text, DovetailConnection? connection = null) => (CommandText, Connection) = (text, connection);

    [AllowNull]
    public override string CommandText
    {
        get => text;
        set
        {
            if (text == (value ?? "")) return;
            Unprepare();
            text = value ?? "";
        }
    }

    public new DovetailConnection? Connection
    {
        get => connection;
        set
        {
            if (connection == value) return;
            Unprepare();
            connection?.Remove(this);
            connection = value;
        }
    }

    /// <summary>Seconds, 0 for no limit. A query that takes longer fails with the code 57014.</summary>
    public override int CommandTimeout
    {
        get => timeout ?? connection?.DefaultTimeout ?? 0;
        set => timeout = value >= 0 ? value : throw new ArgumentException("The timeout is negative.");
    }

    public override CommandType CommandType
    {
        get => CommandType.Text;
        set { if (value != CommandType.Text) throw new NotSupportedException("There are only commands with a text."); }
    }

    public override bool DesignTimeVisible { get; set; }
    public override UpdateRowSource UpdatedRowSource { get; set; }
    public new DovetailParameterCollection Parameters { get; } = [];
    public new DovetailTransaction? Transaction { get; set; }
    protected override DbParameterCollection DbParameterCollection => Parameters;
    protected override DbConnection? DbConnection { get => Connection; set => Connection = (DovetailConnection?)value; }
    protected override DbTransaction? DbTransaction { get => Transaction; set => Transaction = (DovetailTransaction?)value; }

    /// <summary>
    /// Ends the command while it runs or its rows are being read: that fails with the code 57014. Has no effect
    /// otherwise. Can be called from another thread.
    /// </summary>
    public override void Cancel()
    {
        if (reader == null) return;
        isCanceled = true;
        connection?.CancelStatement();
    }

    internal bool IsCanceled => isCanceled;

    public new DovetailParameter CreateParameter() => new();
    protected override DbParameter CreateDbParameter() => new DovetailParameter();

    /// <summary>Is done with the first run otherwise.</summary>
    public override void Prepare() => Statements();

    private unsafe List<PreparedText> Statements()
    {
        var open = connection ?? throw new InvalidOperationException("The command has no connection.");
        var handle = open.Handle;
        if (Transaction != null && Transaction.Connection != open) throw new InvalidOperationException("The transaction of the command has ended or belongs to another connection.");
        if (reader != null) throw new InvalidOperationException("A reader of this command is still open.");
        var types = "";
        for (var i = 0; i < Parameters.Count; i++) types += $"{Parameters[i].ParameterName}\0{Parameters[i].SqlType}\0{Parameters[i].Value is DateTime}\0";
        if (prepared != null && types == preparedFor) return prepared;
        Unprepare();
        var made = new List<PreparedText>();
        foreach (var statement in SqlText.Split(text, Parameters))
            fixed (byte* sql = Native.Bytes(statement.Sql, "statement"))
            {
                if (Native.dt_prepare(handle, sql, out var one) != Native.Ok)
                {
                    var error = open.Error();
                    made.ForEach(p => p.Handle.Dispose());
                    throw error;
                }
                made.Add(new PreparedText(new StatementHandle(one), statement));
            }
        if (made.Count == 0) throw new InvalidOperationException("The command has no statement.");
        open.Add(this);
        preparedFor = types;
        return prepared = made;
    }

    private void Unprepare()
    {
        if (reader != null) throw new InvalidOperationException("A reader of this command is still open.");
        prepared?.ForEach(p => p.Handle.Dispose());
        prepared = null;
    }

    /// <summary>The connection is closed. The command can be used again with the next one.</summary>
    internal void Forget()
    {
        reader?.Abandon();
        reader = null;
        Unprepare();
    }

    internal void Done() => reader = null;

    public new DovetailDataReader ExecuteReader() => ExecuteReader(CommandBehavior.Default);

    public new DovetailDataReader ExecuteReader(CommandBehavior behavior)
    {
        if ((behavior & CommandBehavior.SchemaOnly) != 0) throw new NotSupportedException("Columns are known only when a statement runs.");
        var statements = Statements();
        isCanceled = false;
        reader = new DovetailDataReader(this, connection!, statements, behavior);
        try
        {
            reader.NextResult();
            return reader;
        }
        catch
        {
            reader?.Abandon();
            reader = null;
            throw;
        }
    }

    protected override DbDataReader ExecuteDbDataReader(CommandBehavior behavior) => ExecuteReader(behavior);

    /// <summary>The number of changed rows, -1 if no statement changes rows.</summary>
    public override int ExecuteNonQuery()
    {
        using var reader = ExecuteReader();
        while (reader.NextResult()) { }
        return reader.RecordsAffected;
    }

    /// <summary>The first value of the first row, null if there is none.</summary>
    public override object? ExecuteScalar()
    {
        using var reader = ExecuteReader();
        return reader.Read() && reader.FieldCount > 0 ? reader.GetValue(0) : null;
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing)
        {
            reader?.Dispose();
            Unprepare();
            connection?.Remove(this);
        }
        base.Dispose(disposing);
    }
}
