using System.Data.Common;

namespace DovetailDB;

/// <summary>For programs that work with any database.</summary>
public sealed class DovetailFactory : DbProviderFactory
{
    public static readonly DovetailFactory Instance = new();
    private DovetailFactory() { }
    public override DbConnection CreateConnection() => new DovetailConnection();
    public override DbCommand CreateCommand() => new DovetailCommand();
    public override DbParameter CreateParameter() => new DovetailParameter();
    public override DbConnectionStringBuilder CreateConnectionStringBuilder() => new DovetailConnectionStringBuilder();
}
