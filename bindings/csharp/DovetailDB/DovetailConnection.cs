using System.Data;
using System.Data.Common;
using System.Diagnostics.CodeAnalysis;

namespace DovetailDB;

/// <summary>
/// A connection to a database file in this process. Connections to the same file work at the same time; one
/// connection serves one thread at a time.
/// </summary>
public sealed class DovetailConnection : DbConnection
{
    private DovetailConnectionStringBuilder settings = new();
    private OpenFile? file;
    private ConnectionHandle? handle;
    private readonly HashSet<DovetailCommand> commands = [];

    public DovetailConnection() { }
    public DovetailConnection(string? connectionString) => ConnectionString = connectionString;

    [AllowNull]
    public override string ConnectionString
    {
        get => settings.ConnectionString;
        set
        {
            if (handle != null) throw new InvalidOperationException("The connection is open.");
            settings = new DovetailConnectionStringBuilder(value);
        }
    }

    public override string Database => "main";
    public override string DataSource => settings.DataSource;
    public override unsafe string ServerVersion => Native.Text(Native.dt_version());
    public override ConnectionState State => handle != null ? ConnectionState.Open : ConnectionState.Closed;
    protected override DbProviderFactory DbProviderFactory => DovetailFactory.Instance;
    internal int DefaultTimeout => settings.DefaultTimeout;
    internal DovetailTransaction? Transaction { get; set; }
    internal ConnectionHandle Handle => handle ?? throw new InvalidOperationException("The connection is not open.");

    public override void Open()
    {
        if (handle != null) throw new InvalidOperationException("The connection is already open.");
        (file, handle) = OpenFile.Connect(settings);
        OnStateChange(new StateChangeEventArgs(ConnectionState.Closed, ConnectionState.Open));
    }

    /// <summary>An open transaction is rolled back, and open readers are closed.</summary>
    public override void Close()
    {
        if (handle == null) return;
        foreach (var command in commands.ToArray()) command.Forget();
        commands.Clear();
        Transaction?.End();
        handle.Dispose();
        handle = null;
        file!.Leave();
        file = null;
        OnStateChange(new StateChangeEventArgs(ConnectionState.Open, ConnectionState.Closed));
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing) Close();
        else
        {
            // The program forgot to close it.
            handle?.Dispose();
            file?.Leave();
        }
        base.Dispose(disposing);
    }

    /// <summary>Closes files that were kept open for later connections.</summary>
    public static void ClearAllPools() => OpenFile.Close(null);

    /// <summary>The same for the file of this connection.</summary>
    public static void ClearPool(DovetailConnection connection) => OpenFile.Close(Path.GetFullPath(connection.DataSource));

    /// <summary>Writes the log into the database file.</summary>
    public void Checkpoint()
    {
        if (Native.dt_checkpoint(Handle) != Native.Ok) throw Error();
    }

    public override void ChangeDatabase(string databaseName) => throw new NotSupportedException("A file has one database.");

    public new DovetailCommand CreateCommand() => new(null, this) { Transaction = Transaction };
    protected override DbCommand CreateDbCommand() => CreateCommand();

    public new DovetailTransaction BeginTransaction() => BeginTransaction(IsolationLevel.Unspecified);

    /// <summary>ReadCommitted is the default. RepeatableRead and Snapshot keep one state of the data for the whole transaction.</summary>
    public new DovetailTransaction BeginTransaction(IsolationLevel level)
    {
        if (Transaction != null) throw new InvalidOperationException("The connection already has a transaction.");
        return Transaction = new DovetailTransaction(this, level);
    }

    protected override DbTransaction BeginDbTransaction(IsolationLevel level) => BeginTransaction(level);

    /// <summary>Can come from another thread, also while the connection is being closed.</summary>
    internal void CancelStatement()
    {
        if (handle is not { } open) return;
        try { Native.dt_cancel(open); }
        catch (ObjectDisposedException) { }
    }

    internal DovetailException Error() => Native.Error(Handle);

    internal unsafe void Run(string sql)
    {
        fixed (byte* text = Native.Bytes(sql, "statement"))
            if (Native.dt_exec(Handle, text, null) != Native.Ok) throw Error();
    }

    internal void Add(DovetailCommand command) => commands.Add(command);
    internal void Remove(DovetailCommand command) => commands.Remove(command);
}
