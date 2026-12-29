using System.Data;
using System.Data.Common;

namespace DovetailDB;

/// <summary>
/// After an error in a transaction only a rollback is accepted, as in PostgreSQL: of all, or to a savepoint.
/// </summary>
public sealed class DovetailTransaction : DbTransaction
{
    private DovetailConnection? connection;

    internal DovetailTransaction(DovetailConnection connection, IsolationLevel level)
    {
        IsolationLevel = level == IsolationLevel.Unspecified ? IsolationLevel.ReadCommitted : level;
        connection.Run("BEGIN ISOLATION LEVEL " + level switch
        {
            IsolationLevel.Unspecified or IsolationLevel.ReadCommitted or IsolationLevel.ReadUncommitted => "READ COMMITTED",
            IsolationLevel.RepeatableRead or IsolationLevel.Snapshot => "REPEATABLE READ",
            IsolationLevel.Serializable => "SERIALIZABLE",
            _ => throw new NotSupportedException($"The isolation level {level} is not supported."),
        });
        this.connection = connection;
    }

    protected override DbConnection? DbConnection => connection;
    public new DovetailConnection? Connection => connection;
    public override IsolationLevel IsolationLevel { get; }
    public override bool SupportsSavepoints => true;

    private DovetailConnection Open => connection ?? throw new InvalidOperationException("The transaction has ended.");

    /// <summary>Throws if a statement of the transaction has failed; everything is rolled back then.</summary>
    public override void Commit() => Finish(Native.dt_commit);
    public override void Rollback() => Finish(Native.dt_rollback);

    private void Finish(Func<ConnectionHandle, int> how)
    {
        var open = Open;
        End();
        if (how(open.Handle) != Native.Ok) throw open.Error();
    }

    internal void End()
    {
        if (connection != null) connection.Transaction = null;
        connection = null;
    }

    private static string Quoted(string name) => name.Length > 0 ? $"\"{name.Replace("\"", "\"\"")}\"" : throw new ArgumentException("A savepoint needs a name.");
    public override void Save(string savepointName) => Open.Run("SAVEPOINT " + Quoted(savepointName));
    public override void Rollback(string savepointName) => Open.Run("ROLLBACK TO SAVEPOINT " + Quoted(savepointName));
    public override void Release(string savepointName) => Open.Run("RELEASE SAVEPOINT " + Quoted(savepointName));

    protected override void Dispose(bool disposing)
    {
        if (disposing && connection != null) Rollback();
        base.Dispose(disposing);
    }
}
