using System.Collections;
using System.Data;
using System.Data.Common;
using System.Diagnostics.CodeAnalysis;

namespace DovetailDB;

public sealed class DovetailParameter : DbParameter
{
    private DbType? type;
    private string name = "", column = "";

    public DovetailParameter() { }
    public DovetailParameter(string? name, object? value) => (ParameterName, Value) = (name, value);

    /// <summary>With or without @ in front. Without a name the place counts: $1 is the first.</summary>
    [AllowNull] public override string ParameterName { get => name; set => name = value ?? ""; }
    public override object? Value { get; set; }

    /// <summary>Any type of SQL, such as <c>jsonb</c>. Rarely needed: the value or the statement tells the type.</summary>
    public string DataTypeName { get; set; } = "";

    public override DbType DbType { get => type ?? DbType.Object; set => type = value; }
    public override void ResetDbType() => type = null;

    public override ParameterDirection Direction
    {
        get => ParameterDirection.Input;
        set { if (value != ParameterDirection.Input) throw new NotSupportedException("There are only input parameters."); }
    }

    public override bool IsNullable { get; set; } = true;
    public override int Size { get; set; }
    [AllowNull] public override string SourceColumn { get => column; set => column = value ?? ""; }
    public override bool SourceColumnNullMapping { get; set; }

    internal string SqlType => DataTypeName.Length > 0 ? DataTypeName : type switch
    {
        DbType.Boolean => "bool",
        DbType.Byte or DbType.SByte or DbType.Int16 => "int2",
        DbType.UInt16 or DbType.Int32 => "int4",
        DbType.UInt32 or DbType.Int64 => "int8",
        DbType.UInt64 or DbType.Decimal or DbType.Currency or DbType.VarNumeric => "numeric",
        DbType.Single => "float4",
        DbType.Double => "float8",
        DbType.Guid => "uuid",
        DbType.Binary => "bytea",
        DbType.Date => "date",
        DbType.Time => "time",
        DbType.DateTime2 => "timestamp",
        DbType.DateTimeOffset => "timestamptz",
        DbType.AnsiString or DbType.AnsiStringFixedLength or DbType.String or DbType.StringFixedLength => "",
        // DateTime fits both kinds of timestamps.
        _ => Value is null or DBNull ? "" : SqlValue.SqlTypeOf(Value.GetType()),
    };

    internal unsafe void Bind(StatementHandle statement, int index)
    {
        var code = Value switch
        {
            null or DBNull => Native.dt_bind_null(statement, index),
            bool b => Native.dt_bind_bool(statement, index, b ? 1 : 0),
            sbyte or byte or short or ushort or int or uint or long => Native.dt_bind_int64(statement, index, Convert.ToInt64(Value)),
            float or double => Native.dt_bind_double(statement, index, Convert.ToDouble(Value)),
            byte[] bytes => BindBytes(statement, index, bytes),
            ReadOnlyMemory<byte> bytes => BindBytes(statement, index, bytes.ToArray()),
            // A time of day has no days.
            TimeSpan t when type == DbType.Time => BindText(statement, index, SqlValue.Write(TimeOnly.FromTimeSpan(t))),
            _ => BindText(statement, index, SqlValue.Write(Value)),
        };
        if (code != Native.Ok) throw new ArgumentException($"The value of the parameter {(name.Length > 0 ? name : index)} cannot be used.");
    }

    private static unsafe int BindText(StatementHandle statement, int index, string value)
    {
        var bytes = Native.Bytes(value, "parameter");
        fixed (byte* text = bytes) return Native.dt_bind_text(statement, index, text, (nuint)(bytes.Length - 1));
    }

    private static unsafe int BindBytes(StatementHandle statement, int index, byte[] value)
    {
        fixed (byte* data = value) return Native.dt_bind_blob(statement, index, data, (nuint)value.Length);
    }
}

public sealed class DovetailParameterCollection : DbParameterCollection
{
    private readonly List<DovetailParameter> items = [];

    public override int Count => items.Count;
    public override object SyncRoot => ((ICollection)items).SyncRoot;
    public new DovetailParameter this[int index] { get => items[index]; set => items[index] = value; }
    public new DovetailParameter this[string name] { get => items[Known(name)]; set => items[Known(name)] = value; }

    public DovetailParameter Add(DovetailParameter parameter)
    {
        items.Add(parameter);
        return parameter;
    }

    public DovetailParameter Add(string name, DbType type) => Add(new DovetailParameter { ParameterName = name, DbType = type });
    public DovetailParameter AddWithValue(string name, object? value) => Add(new DovetailParameter(name, value));

    public override int Add(object value)
    {
        items.Add(Checked(value));
        return items.Count - 1;
    }

    public override void AddRange(Array values)
    {
        foreach (var value in values) Add(value);
    }

    private static DovetailParameter Checked(object? value) => value as DovetailParameter ?? throw new InvalidCastException("The parameter is not a DovetailParameter.");
    private static ReadOnlySpan<char> Bare(string name) => name.Length > 0 && name[0] is '@' or ':' or '$' ? name.AsSpan(1) : name;
    private int Known(string name) => IndexOf(name) is var i and >= 0 ? i : throw new ArgumentException($"There is no parameter {name}.");

    /// <summary>Upper and lower case are the same.</summary>
    public override int IndexOf(string parameterName)
    {
        for (var i = 0; i < items.Count; i++)
            if (items[i].ParameterName.Length > 0 && Bare(items[i].ParameterName).Equals(Bare(parameterName), StringComparison.OrdinalIgnoreCase)) return i;
        return -1;
    }

    public override int IndexOf(object value) => items.IndexOf(Checked(value));
    public override bool Contains(object value) => value is DovetailParameter p && items.Contains(p);
    public override bool Contains(string value) => IndexOf(value) >= 0;
    public override void CopyTo(Array array, int index) => ((ICollection)items).CopyTo(array, index);
    public override IEnumerator GetEnumerator() => items.GetEnumerator();
    public override void Insert(int index, object value) => items.Insert(index, Checked(value));
    public override void Remove(object value) => items.Remove(Checked(value));
    public override void RemoveAt(int index) => items.RemoveAt(index);
    public override void RemoveAt(string parameterName) => items.RemoveAt(Known(parameterName));
    public override void Clear() => items.Clear();
    protected override DbParameter GetParameter(int index) => this[index];
    protected override DbParameter GetParameter(string parameterName) => this[parameterName];
    protected override void SetParameter(int index, DbParameter value) => this[index] = Checked(value);
    protected override void SetParameter(string parameterName, DbParameter value) => this[parameterName] = Checked(value);
}
