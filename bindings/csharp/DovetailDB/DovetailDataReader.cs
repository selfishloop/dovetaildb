using System.Collections;
using System.Data;
using System.Data.Common;
using System.Runtime.InteropServices;

namespace DovetailDB;

/// <summary>
/// The rows of a command, one after another. Statements after the current one run with <see cref="NextResult"/>
/// or, at the latest, when the reader is closed.
/// </summary>
public sealed class DovetailDataReader : DbDataReader
{
    private readonly DovetailCommand command;
    private readonly DovetailConnection connection;
    private readonly List<DovetailCommand.PreparedText> statements;
    private readonly CommandBehavior behavior;
    private int next;
    private long affected = -1;
    private Column[] columns = [];
    private bool isClosed, isFailed, isWaiting, isOnRow;

    private readonly record struct Column(string Name, string TypeName, uint Oid);

    internal DovetailDataReader(DovetailCommand command, DovetailConnection connection, List<DovetailCommand.PreparedText> statements, CommandBehavior behavior) =>
        (this.command, this.connection, this.statements, this.behavior) = (command, connection, statements, behavior);

    private StatementHandle Current => statements[next - 1].Handle;

    /// <summary>Runs statements until one has columns.</summary>
    public override unsafe bool NextResult()
    {
        CheckOpen();
        if (next > 0) Native.dt_reset(Current);
        (columns, hasRows, isWaiting, isOnRow) = ([], false, false, false);
        if (isFailed) return false;
        while (next < statements.Count)
        {
            var (handle, text) = statements[next++];
            for (var i = 0; i < text.Parameters.Length; i++) command.Parameters[text.Parameters[i]].Bind(handle, i + 1);
            hasRows = isWaiting = Start(handle);
            var rows = Native.dt_rows_affected(handle);
            if (text.CountsRows || rows > 0) affected = Math.Max(affected, 0) + (long)rows;
            var count = Native.dt_column_count(handle);
            if (count > 0)
            {
                columns = new Column[count];
                for (var i = 0; i < count; i++)
                    columns[i] = new Column(Native.Text(Native.dt_column_name(handle, i)), Native.Text(Native.dt_column_sql_type(handle, i)), Native.dt_column_type_oid(handle, i));
                return true;
            }
            Native.dt_reset(handle);
        }
        return false;
    }

    /// <summary>Runs the statement to its first row, within the time limit.</summary>
    private bool Start(StatementHandle handle)
    {
        var limit = command.CommandTimeout;
        if (limit == 0) return Step(handle);
        try { connection.Run($"SET statement_timeout = '{limit}s'"); }
        // After an error in a transaction; the statement says the same unless it is the rollback.
        catch (DovetailException e) when (e.SqlState == "25P02") { return Step(handle); }
        try { return Step(handle); }
        finally
        {
            try { connection.Run("RESET statement_timeout"); }
            // The rollback takes the setting back.
            catch (DovetailException) { }
        }
    }

    private bool Step(StatementHandle handle)
    {
        // Also if it was canceled before the statement has started, or between two of them.
        if (command.IsCanceled)
        {
            isFailed = true;
            throw new DovetailException("canceling statement due to user request", "57014");
        }
        switch (Native.dt_step(handle))
        {
            case Native.Row: return true;
            case Native.Done: return false;
            default:
                isFailed = true;
                throw connection.Error();
        }
    }

    public override bool Read()
    {
        CheckOpen();
        if (columns.Length == 0 || !HasRows) return isOnRow = false;
        if (isWaiting) (isWaiting, isOnRow) = (false, true);
        else if (isOnRow) isOnRow = Step(Current);
        return isOnRow;
    }

    public override void Close()
    {
        if (isClosed) return;
        try
        {
            while (!isFailed && !command.IsCanceled && next < statements.Count) NextResult();
        }
        finally
        {
            Abandon();
            command.Done();
            if ((behavior & CommandBehavior.CloseConnection) != 0) connection.Close();
        }
    }

    internal void Abandon()
    {
        if (!isClosed && next > 0) Native.dt_reset(Current);
        (isClosed, isOnRow) = (true, false);
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing) Close();
        base.Dispose(disposing);
    }

    private void CheckOpen()
    {
        if (isClosed) throw new InvalidOperationException("The reader is closed.");
    }

    public override int Depth => 0;
    public override bool HasRows => hasRows;
    private bool hasRows;
    public override bool IsClosed => isClosed;
    public override int RecordsAffected => (int)Math.Min(affected, int.MaxValue);
    public override int FieldCount => columns.Length;
    public override object this[int ordinal] => GetValue(ordinal);
    public override object this[string name] => GetValue(GetOrdinal(name));
    public override string GetName(int ordinal) => columns[ordinal].Name;
    /// <summary>The type in SQL, such as <c>numeric(10,2)</c>.</summary>
    public override string GetDataTypeName(int ordinal) => columns[ordinal].TypeName;
    public override Type GetFieldType(int ordinal) => SqlValue.TypeOf(columns[ordinal].Oid, columns[ordinal].TypeName);
    public override IEnumerator GetEnumerator() => new DbEnumerator(this);

    public override int GetOrdinal(string name)
    {
        var found = Array.FindIndex(columns, c => c.Name == name);
        if (found < 0) found = Array.FindIndex(columns, c => c.Name.Equals(name, StringComparison.OrdinalIgnoreCase));
        return found >= 0 ? found : throw new IndexOutOfRangeException($"There is no column {name}.");
    }

    /// <summary>The number of the type, after a check that there is a value.</summary>
    private uint Check(int ordinal)
    {
        if (!isOnRow) throw new InvalidOperationException("The reader is not on a row.");
        return columns[ordinal].Oid;
    }

    private uint CheckValue(int ordinal) => IsDBNull(ordinal) ? throw new InvalidCastException($"The column {columns[ordinal].Name} is NULL.") : columns[ordinal].Oid;

    public override bool IsDBNull(int ordinal)
    {
        Check(ordinal);
        return Native.dt_column_is_null(Current, ordinal) != 0;
    }

    private unsafe string Text(int ordinal)
    {
        var text = Native.dt_column_text(Current, ordinal, out var length);
        return Marshal.PtrToStringUTF8((nint)text, (int)length);
    }

    private unsafe byte[] Bytes(int ordinal)
    {
        var data = Native.dt_column_blob(Current, ordinal, out var length);
        return new ReadOnlySpan<byte>(data, (int)length).ToArray();
    }

    public override object GetValue(int ordinal)
    {
        var oid = Check(ordinal);
        if (IsDBNull(ordinal)) return DBNull.Value;
        return oid switch
        {
            16 => Native.dt_column_int64(Current, ordinal) != 0,
            20 => Native.dt_column_int64(Current, ordinal),
            21 => (short)Native.dt_column_int64(Current, ordinal),
            23 => (int)Native.dt_column_int64(Current, ordinal),
            700 => (float)Native.dt_column_double(Current, ordinal),
            701 => Native.dt_column_double(Current, ordinal),
            17 => Bytes(ordinal),
            _ when columns[ordinal].TypeName.EndsWith("[]") && SqlValue.ItemOf(oid) == 0 => SqlValue.ReadArray(25, typeof(string), Text(ordinal)),
            _ => SqlValue.Read(oid, Text(ordinal)),
        };
    }

    public override int GetValues(object[] values)
    {
        var count = Math.Min(values.Length, FieldCount);
        for (var i = 0; i < count; i++) values[i] = GetValue(i);
        return count;
    }

    /// <summary>Also DateOnly, TimeOnly, DateTimeOffset, enums, and arrays such as int?[]. NULL is null for T?.</summary>
    public override T GetFieldValue<T>(int ordinal)
    {
        var type = typeof(T);
        if (type == typeof(object)) return (T)GetValue(ordinal);
        var oid = Check(ordinal);
        var inner = Nullable.GetUnderlyingType(type);
        if (inner != null && IsDBNull(ordinal)) return default!;
        CheckValue(ordinal);
        if (type == typeof(string)) return (T)(object)GetString(ordinal);
        if (type.IsArray && type != typeof(byte[]) && columns[ordinal].TypeName.EndsWith("[]"))
            return (T)(object)SqlValue.ReadArray(SqlValue.ItemOf(oid) is var item and > 0 ? item : 25, type.GetElementType()!, Text(ordinal));
        if (type == typeof(Stream)) return (T)(object)GetStream(ordinal);
        if (type == typeof(TextReader)) return (T)(object)GetTextReader(ordinal);
        return (T)SqlValue.Convert(GetValue(ordinal), inner ?? type);
    }

    private long Whole(int ordinal, long least, long most)
    {
        var n = CheckValue(ordinal) is 20 or 21 or 23 ? Native.dt_column_int64(Current, ordinal) : (long)SqlValue.Convert(GetValue(ordinal), typeof(long));
        return n >= least && n <= most ? n : throw new OverflowException($"{n} is too large for the type that was asked for.");
    }

    public override bool GetBoolean(int ordinal) => (bool)SqlValue.Convert(NotNull(ordinal), typeof(bool));
    public override byte GetByte(int ordinal) => (byte)Whole(ordinal, 0, byte.MaxValue);
    public override short GetInt16(int ordinal) => (short)Whole(ordinal, short.MinValue, short.MaxValue);
    public override int GetInt32(int ordinal) => (int)Whole(ordinal, int.MinValue, int.MaxValue);
    public override long GetInt64(int ordinal) => Whole(ordinal, long.MinValue, long.MaxValue);
    public override float GetFloat(int ordinal) => (float)GetDouble(ordinal);

    public override double GetDouble(int ordinal) => CheckValue(ordinal) switch
    {
        700 or 701 or 20 or 21 or 23 => Native.dt_column_double(Current, ordinal),
        1700 => double.Parse(Text(ordinal), System.Globalization.CultureInfo.InvariantCulture),
        _ => (double)SqlValue.Convert(GetValue(ordinal), typeof(double)),
    };

    public override decimal GetDecimal(int ordinal) => (decimal)SqlValue.Convert(NotNull(ordinal), typeof(decimal));
    public override DateTime GetDateTime(int ordinal) => (DateTime)SqlValue.Convert(NotNull(ordinal), typeof(DateTime));
    public override Guid GetGuid(int ordinal) => (Guid)SqlValue.Convert(NotNull(ordinal), typeof(Guid));
    public override char GetChar(int ordinal) => (char)SqlValue.Convert(NotNull(ordinal), typeof(char));

    /// <summary>Works for every type and gives what PostgreSQL shows.</summary>
    public override string GetString(int ordinal) => CheckValue(ordinal) == 17 ? "\\x" + Convert.ToHexString(Bytes(ordinal)).ToLowerInvariant() : Text(ordinal);

    private object NotNull(int ordinal)
    {
        CheckValue(ordinal);
        return GetValue(ordinal);
    }

    public override long GetBytes(int ordinal, long dataOffset, byte[]? buffer, int bufferOffset, int length) =>
        Part(NotNull(ordinal) as byte[] ?? throw new InvalidCastException("The column is not bytea."), dataOffset, buffer, bufferOffset, length);

    public override long GetChars(int ordinal, long dataOffset, char[]? buffer, int bufferOffset, int length) =>
        Part(GetString(ordinal).ToCharArray(), dataOffset, buffer, bufferOffset, length);

    private static long Part<T>(T[] all, long from, T[]? buffer, int to, int length)
    {
        if (buffer == null) return all.Length;
        var count = (int)Math.Clamp(all.Length - from, 0, Math.Min(length, buffer.Length - to));
        if (count > 0) Array.Copy(all, from, buffer, to, count);
        return count;
    }

    public override Stream GetStream(int ordinal) => new MemoryStream((byte[])SqlValue.Convert(NotNull(ordinal), typeof(byte[])), false);

    /// <summary>What <see cref="DataTable.Load(IDataReader)"/> needs.</summary>
    public override DataTable? GetSchemaTable()
    {
        if (columns.Length == 0) return null;
        var table = new DataTable("SchemaTable");
        foreach (var (name, type) in new[]
                 {
                     (SchemaTableColumn.ColumnName, typeof(string)), (SchemaTableColumn.ColumnOrdinal, typeof(int)), (SchemaTableColumn.ColumnSize, typeof(int)),
                     (SchemaTableColumn.DataType, typeof(Type)), ("DataTypeName", typeof(string)), (SchemaTableColumn.AllowDBNull, typeof(bool)),
                 })
            table.Columns.Add(name, type);
        for (var i = 0; i < columns.Length; i++) table.Rows.Add(columns[i].Name, i, -1, GetFieldType(i), columns[i].TypeName, true);
        return table;
    }
}
