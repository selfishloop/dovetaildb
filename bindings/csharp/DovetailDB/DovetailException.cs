using System.Data.Common;

namespace DovetailDB;

/// <summary>An error of the database. <see cref="SqlState"/> has the codes of PostgreSQL, such as 23505 for a duplicate key.</summary>
public sealed class DovetailException(string message, string sqlState) : DbException(message)
{
    public override string SqlState { get; } = sqlState;

    /// <summary>Whether the same transaction can succeed when it is run again: a conflict, a deadlock or a lock that was not free.</summary>
    public override bool IsTransient => SqlState is "40001" or "40P01" or "55P03";
}
