namespace DovetailDB;

/// <summary>A file can be opened only once, so all connections of the process to it come from here.</summary>
internal sealed class OpenFile
{
    private static readonly Dictionary<string, OpenFile> Files = new(OperatingSystem.IsWindows() ? StringComparer.OrdinalIgnoreCase : StringComparer.Ordinal);

    /// <summary>What the options are, to refuse others for the same file.</summary>
    private readonly (string Key, bool IsSynchronous, int Pages) options;
    private readonly string path;
    private readonly ConnectionHandle root;
    private int users;
    private bool stays;

    static OpenFile() => AppDomain.CurrentDomain.ProcessExit += (_, _) => Close(null);

    private unsafe OpenFile(string path, DovetailConnectionStringBuilder settings)
    {
        this.path = path;
        options = OptionsOf(settings);
        int code;
        nint db;
        fixed (byte* file = Native.Bytes(path, "path"), key = Native.Bytes(settings.EncryptionKey, "key"))
            code = options.Key.Length > 0
                ? Native.dt_open_encrypted(file, key, out db)
                : Native.dt_open_with_options(file, (nuint)options.Pages, options.IsSynchronous ? 1 : 0, out db);
        if (code != Native.Ok) throw Native.OpenError();
        root = new ConnectionHandle(db);
    }

    private static (string, bool, int) OptionsOf(DovetailConnectionStringBuilder s) => (s.EncryptionKey.ToUpperInvariant(), s.IsSynchronous, s.CachePages);

    public static (OpenFile, ConnectionHandle) Connect(DovetailConnectionStringBuilder settings)
    {
        if (settings.DataSource.Length == 0) throw new InvalidOperationException("The connection string has no Data Source.");
        var path = Path.GetFullPath(settings.DataSource);
        lock (Files)
        {
            if (!Files.TryGetValue(path, out var file)) Files.Add(path, file = new OpenFile(path, settings));
            else if (file.options != OptionsOf(settings)) throw new InvalidOperationException($"{path} is already open with other options.");
            if (Native.dt_connect(file.root, out var connection) != Native.Ok) throw new InvalidOperationException("There is no further connection.");
            file.users++;
            file.stays |= settings.Pooling;
            return (file, new ConnectionHandle(connection));
        }
    }

    public void Leave()
    {
        lock (Files)
            if (--users == 0 && !stays) Close();
    }

    private void Close()
    {
        Files.Remove(path);
        root.Dispose();
    }

    /// <summary>Closes files that no connection uses, all or this one.</summary>
    public static void Close(string? path)
    {
        lock (Files)
            foreach (var file in Files.Values.Where(f => path == null || Files.Comparer.Equals(f.path, path)).ToArray())
                if (file.users == 0) file.Close();
                else file.stays = false;
    }
}
