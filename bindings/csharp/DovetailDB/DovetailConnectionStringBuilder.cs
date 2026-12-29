using System.Data.Common;
using System.Globalization;

namespace DovetailDB;

/// <summary>Reads and writes connection strings such as <c>Data Source=app.dtdb;Synchronous=Normal</c>.</summary>
public sealed class DovetailConnectionStringBuilder : DbConnectionStringBuilder
{
    private static readonly string[] Known = ["Data Source", "Encryption Key", "Synchronous", "Cache Pages", "Pooling", "Default Timeout"];

    public DovetailConnectionStringBuilder() { }

    public DovetailConnectionStringBuilder(string? connectionString)
    {
        ConnectionString = connectionString;
        foreach (string key in Keys)
            if (!Known.Contains(key, StringComparer.OrdinalIgnoreCase)) throw new ArgumentException($"The connection string has an unknown word: {key}. Known are {string.Join(", ", Known)}.");
        _ = (IsSynchronous, CachePages, Pooling, DefaultTimeout);
        if (EncryptionKey.Length > 0 && (ContainsKey("Synchronous") || ContainsKey("Cache Pages")))
            throw new ArgumentException("Encryption Key cannot be used together with Synchronous or Cache Pages.");
    }

    private string Get(string key, string other) => TryGetValue(key, out var value) ? Convert.ToString(value, CultureInfo.InvariantCulture)! : other;

    private int Number(string key, int other, int least) =>
        int.TryParse(Get(key, other.ToString(CultureInfo.InvariantCulture)), NumberStyles.None, CultureInfo.InvariantCulture, out var n) && n >= least
            ? n : throw new ArgumentException($"{key} is not a number from {least}.");

    /// <summary>The file.</summary>
    public string DataSource { get => Get("Data Source", ""); set => this["Data Source"] = value; }

    /// <summary>64 hexadecimal digits.</summary>
    public string EncryptionKey { get => Get("Encryption Key", ""); set => this["Encryption Key"] = value; }

    /// <summary>Full (default): a committed transaction survives a power failure. Normal: the last ones may be lost then.</summary>
    public bool IsSynchronous
    {
        get => Get("Synchronous", "Full").ToUpperInvariant() switch { "FULL" => true, "NORMAL" => false, _ => throw new ArgumentException("Synchronous is Full or Normal.") };
        set => this["Synchronous"] = value ? "Full" : "Normal";
    }

    /// <summary>Pages of 16 KB in memory.</summary>
    public int CachePages { get => Number("Cache Pages", 4096, 64); set => this["Cache Pages"] = value; }

    /// <summary>Whether the file stays open for the next connection after the last one is closed (default).</summary>
    public bool Pooling
    {
        get => bool.TryParse(Get("Pooling", "True"), out var value) ? value : throw new ArgumentException("Pooling is True or False.");
        set => this["Pooling"] = value;
    }

    /// <summary>Seconds for <see cref="DovetailCommand.CommandTimeout"/> of new commands, 0 (default) for no limit.</summary>
    public int DefaultTimeout { get => Number("Default Timeout", 0, 0); set => this["Default Timeout"] = value; }
}
