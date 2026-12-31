using System.Reflection;
using System.Runtime.InteropServices;
using System.Text;

namespace DovetailDB;

/// <summary>The functions of <c>include/dovetail.h</c>.</summary>
internal static unsafe class Native
{
    private const string Library = "dovetail_ffi";
    public const int Ok = 0, Row = 100, Done = 101;

    static Native() => NativeLibrary.SetDllImportResolver(typeof(Native).Assembly, Find);

    /// <summary>The file in DOVETAIL_LIB_PATH, then what .NET finds, then the build folder of the repository.</summary>
    private static nint Find(string name, Assembly assembly, DllImportSearchPath? path)
    {
        if (name != Library) return 0;
        if (Environment.GetEnvironmentVariable("DOVETAIL_LIB_PATH") is { Length: > 0 } file) return NativeLibrary.Load(file);
        if (NativeLibrary.TryLoad(name, assembly, path, out var library)) return library;
        var fileName = OperatingSystem.IsWindows() ? "dovetail_ffi.dll" : OperatingSystem.IsMacOS() ? "libdovetail_ffi.dylib" : "libdovetail_ffi.so";
        for (var folder = new DirectoryInfo(AppContext.BaseDirectory); folder != null; folder = folder.Parent)
            if (File.Exists(Path.Combine(folder.FullName, "include", "dovetail.h"))
                && NativeLibrary.TryLoad(Path.Combine(folder.FullName, "target", "release", fileName), out library)) return library;
        return 0; // .NET reports the missing library.
    }

    [DllImport(Library)] public static extern byte* dt_version();
    [DllImport(Library)] public static extern int dt_open_with_options(byte* path, nuint pages, int syncFull, out nint db);
    [DllImport(Library)] public static extern int dt_open_encrypted(byte* path, byte* keyHex, out nint db);
    [DllImport(Library)] public static extern int dt_connect(ConnectionHandle db, out nint connection);
    [DllImport(Library)] public static extern int dt_close(nint db);
    [DllImport(Library)] public static extern int dt_checkpoint(ConnectionHandle db);
    [DllImport(Library)] public static extern byte* dt_last_error(ConnectionHandle db);
    [DllImport(Library)] public static extern byte* dt_last_sqlstate(ConnectionHandle db);
    [DllImport(Library)] private static extern byte* dt_last_error(nint none);
    [DllImport(Library)] private static extern byte* dt_last_sqlstate(nint none);
    [DllImport(Library)] public static extern int dt_begin(ConnectionHandle db);
    [DllImport(Library)] public static extern int dt_commit(ConnectionHandle db);
    [DllImport(Library)] public static extern int dt_rollback(ConnectionHandle db);
    [DllImport(Library)] public static extern int dt_cancel(ConnectionHandle db);
    [DllImport(Library)] public static extern int dt_exec(ConnectionHandle db, byte* sql, ulong* rows);
    [DllImport(Library)] public static extern int dt_prepare(ConnectionHandle db, byte* sql, out nint statement);
    [DllImport(Library)] public static extern int dt_bind_null(StatementHandle statement, int index);
    [DllImport(Library)] public static extern int dt_bind_bool(StatementHandle statement, int index, int value);
    [DllImport(Library)] public static extern int dt_bind_int64(StatementHandle statement, int index, long value);
    [DllImport(Library)] public static extern int dt_bind_double(StatementHandle statement, int index, double value);
    [DllImport(Library)] public static extern int dt_bind_text(StatementHandle statement, int index, byte* text, nuint length);
    [DllImport(Library)] public static extern int dt_bind_blob(StatementHandle statement, int index, byte* data, nuint length);
    [DllImport(Library)] public static extern int dt_step(StatementHandle statement);
    [DllImport(Library)] public static extern int dt_reset(StatementHandle statement);
    [DllImport(Library)] public static extern int dt_finalize(nint statement);
    [DllImport(Library)] public static extern int dt_column_count(StatementHandle statement);
    [DllImport(Library)] public static extern byte* dt_column_name(StatementHandle statement, int column);
    [DllImport(Library)] public static extern byte* dt_column_sql_type(StatementHandle statement, int column);
    [DllImport(Library)] public static extern uint dt_column_type_oid(StatementHandle statement, int column);
    [DllImport(Library)] public static extern int dt_column_is_null(StatementHandle statement, int column);
    [DllImport(Library)] public static extern long dt_column_int64(StatementHandle statement, int column);
    [DllImport(Library)] public static extern double dt_column_double(StatementHandle statement, int column);
    [DllImport(Library)] public static extern byte* dt_column_text(StatementHandle statement, int column, out nuint length);
    [DllImport(Library)] public static extern byte* dt_column_blob(StatementHandle statement, int column, out nuint length);
    [DllImport(Library)] public static extern ulong dt_rows_affected(StatementHandle statement);

    public static string Text(byte* text) => Marshal.PtrToStringUTF8((nint)text) ?? "";

    /// <summary>A C string. A NUL inside would silently cut it off.</summary>
    public static byte[] Bytes(string text, string what)
    {
        if (text.Contains('\0')) throw new ArgumentException($"The {what} contains a NUL character.");
        var bytes = new byte[Encoding.UTF8.GetByteCount(text) + 1];
        Encoding.UTF8.GetBytes(text, bytes);
        return bytes;
    }

    public static DovetailException Error(ConnectionHandle db) => new(Text(dt_last_error(db)), Text(dt_last_sqlstate(db)));

    /// <summary>Why this thread could not open a file.</summary>
    public static DovetailException OpenError() => new(Text(dt_last_error(0)), Text(dt_last_sqlstate(0)));
}

/// <summary>A connection of the library. It is also closed if a program forgets to.</summary>
internal sealed class ConnectionHandle : SafeHandle
{
    public ConnectionHandle(nint handle) : base(0, true) => SetHandle(handle);
    public override bool IsInvalid => handle == 0;
    protected override bool ReleaseHandle() => Native.dt_close(handle) == Native.Ok;
}

internal sealed class StatementHandle : SafeHandle
{
    public StatementHandle(nint handle) : base(0, true) => SetHandle(handle);
    public override bool IsInvalid => handle == 0;
    protected override bool ReleaseHandle() => Native.dt_finalize(handle) == Native.Ok;
}
