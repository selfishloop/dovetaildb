using System.Collections;
using System.Globalization;
using System.Numerics;
using System.Text;

namespace DovetailDB;

/// <summary>Values of .NET as text of PostgreSQL and back.</summary>
internal static class SqlValue
{
    private static readonly CultureInfo Culture = CultureInfo.InvariantCulture;

    /// <summary>The numbers of PostgreSQL for a type and its array, and what .NET has for it.</summary>
    private static readonly (uint Oid, uint Array, Type Type)[] Types =
    [
        (16, 1000, typeof(bool)), (21, 1005, typeof(short)), (23, 1007, typeof(int)), (20, 1016, typeof(long)),
        (700, 1021, typeof(float)), (701, 1022, typeof(double)), (1700, 1231, typeof(decimal)), (17, 1001, typeof(byte[])),
        (1082, 1182, typeof(DateTime)), (1083, 1183, typeof(TimeSpan)), (1114, 1115, typeof(DateTime)), (1184, 1185, typeof(DateTime)),
        (1186, 1187, typeof(TimeSpan)), (2950, 2951, typeof(Guid)), (25, 1009, typeof(string)),
    ];

    public static Type TypeOf(uint oid, string name)
    {
        foreach (var type in Types)
            if (type.Oid == oid) return type.Type;
            else if (type.Array == oid) return type.Type.MakeArrayType();
        return name.EndsWith("[]") ? typeof(string[]) : typeof(string);
    }

    /// <summary>The type of a value in SQL, or "" if the statement decides. A string and a DateTime fit several types.</summary>
    public static string SqlTypeOf(Type type)
    {
        type = Nullable.GetUnderlyingType(type) ?? type;
        if (type.IsEnum) type = Enum.GetUnderlyingType(type);
        if (type == typeof(int) || type == typeof(ushort)) return "int4";
        if (type == typeof(short) || type == typeof(byte) || type == typeof(sbyte)) return "int2";
        if (type == typeof(float)) return "float4";
        if (type == typeof(decimal) || type == typeof(ulong) || type == typeof(BigInteger)) return "numeric";
        if (type == typeof(Guid)) return "uuid";
        if (type == typeof(DateTimeOffset)) return "timestamptz";
        if (type == typeof(DateOnly)) return "date";
        if (type == typeof(TimeOnly)) return "time";
        if (type == typeof(TimeSpan)) return "interval";
        if (type == typeof(byte[]) || ElementOf(type) is not { } element) return "";
        var item = element == typeof(string) ? "text" : element == typeof(long) || element == typeof(uint) ? "int8" : element == typeof(bool) ? "bool"
            : element == typeof(double) ? "float8" : element == typeof(byte[]) ? "bytea" : SqlTypeOf(element);
        return item.Length > 0 ? item + "[]" : "";
    }

    private static Type? ElementOf(Type type) => type.IsArray ? type.GetElementType()
        : type.IsGenericType && type.GetInterfaces().Contains(typeof(IList)) ? type.GetGenericArguments()[0] : null;

    public static string Write(object value) => value switch
    {
        string s => s,
        bool b => b ? "true" : "false",
        DateTime d when d == DateTime.MaxValue => "infinity",
        DateTime d when d == DateTime.MinValue => "-infinity",
        // With an offset it is right for both kinds of columns: one without a time zone takes the time as it is.
        DateTime d => d.ToString("yyyy-MM-dd HH:mm:ss.ffffff", Culture) + d.Kind switch { DateTimeKind.Utc => "+00", DateTimeKind.Local => d.ToString("zzz", Culture), _ => "" },
        DateTimeOffset d => d.ToString("yyyy-MM-dd HH:mm:ss.ffffffzzz", Culture),
        DateOnly d => d == DateOnly.MaxValue ? "infinity" : d == DateOnly.MinValue ? "-infinity" : d.ToString("yyyy-MM-dd", Culture),
        TimeOnly t => t.ToString("HH:mm:ss.ffffff", Culture),
        TimeSpan t => ((t.Ticks - t.Ticks % 10) / 1e7m).ToString(Culture) + " seconds",
        byte[] b => "\\x" + System.Convert.ToHexString(b),
        float f => f.ToString("R", Culture),
        double d => d.ToString("R", Culture),
        Enum e => System.Convert.ToString(System.Convert.ChangeType(e, Enum.GetUnderlyingType(e.GetType()), Culture), Culture)!,
        char or decimal or Guid or BigInteger or sbyte or byte or short or ushort or int or uint or long or ulong => System.Convert.ToString(value, Culture)!,
        IList list => WriteArray(list),
        _ => throw new NotSupportedException($"A parameter cannot be a {value.GetType()}."),
    };

    private static string WriteArray(IList list)
    {
        if (list is Array { Rank: > 1 }) throw new NotSupportedException("A parameter cannot be an array with several dimensions.");
        var text = new StringBuilder("{");
        foreach (var item in list)
        {
            if (text.Length > 1) text.Append(',');
            if (item is null or DBNull) text.Append("NULL");
            else if (item is IList and not byte[]) text.Append(WriteArray((IList)item));
            else text.Append('"').Append(Write(item).Replace("\\", "\\\\").Replace("\"", "\\\"")).Append('"');
        }
        return text.Append('}').ToString();
    }

    public static object Read(uint oid, string text)
    {
        switch (oid)
        {
            case 16: return text is "t" or "true";
            case 21: return short.Parse(text, Culture);
            case 23: return int.Parse(text, Culture);
            case 20: return long.Parse(text, Culture);
            case 700: return (float)ReadDouble(text);
            case 701: return ReadDouble(text);
            case 1700:
                return decimal.TryParse(text, NumberStyles.AllowLeadingSign | NumberStyles.AllowDecimalPoint, Culture, out var number)
                    ? number : throw new OverflowException($"A decimal cannot hold {text}. GetString and GetDouble can read it.");
            case 17: return System.Convert.FromHexString(text.AsSpan(2));
            case 2950: return Guid.Parse(text);
            case 1082 or 1114 or 1184: return ReadDate(text, oid == 1184);
            case 1083: return ReadTime(text);
            case 1186: return ReadInterval(text);
        }
        foreach (var type in Types)
            if (type.Array == oid) return ReadArray(type.Oid, type.Type, text);
        return text;
    }

    private static double ReadDouble(string text) => text switch
    {
        "Infinity" => double.PositiveInfinity,
        "-Infinity" => double.NegativeInfinity,
        _ => double.Parse(text, NumberStyles.Float, Culture), // also NaN
    };

    private static DateTime ReadDate(string text, bool hasZone)
    {
        if (text == "infinity") return DateTime.MaxValue;
        if (text == "-infinity") return DateTime.MinValue;
        string[] formats = hasZone ? ["yyyy-MM-dd HH:mm:ss.FFFFFFzz", "yyyy-MM-dd HH:mm:ss.FFFFFFzzz"] : ["yyyy-MM-dd HH:mm:ss.FFFFFF", "yyyy-MM-dd"];
        var style = hasZone ? DateTimeStyles.AdjustToUniversal : DateTimeStyles.None;
        return DateTime.TryParseExact(text, formats, Culture, style, out var date)
            ? date : throw new OverflowException($"A DateTime cannot hold {text}. GetString can read it.");
    }

    private static TimeSpan ReadTime(string text) =>
        text == "24:00:00" ? TimeSpan.FromDays(1) : TimeOnly.ParseExact(text, "HH:mm:ss.FFFFFF", Culture).ToTimeSpan();

    /// <summary>Such as <c>-3 days +04:05:06.5</c>. A month has no fixed length.</summary>
    private static TimeSpan ReadInterval(string text)
    {
        var ticks = 0L;
        var words = text.Split(' ');
        for (var i = 0; i < words.Length; i++)
        {
            if (i + 1 < words.Length && words[i + 1] is "day" or "days") ticks += long.Parse(words[i++], NumberStyles.AllowLeadingSign, Culture) * TimeSpan.TicksPerDay;
            else if (words[i].Split(':') is [var h, var m, var s])
            {
                var part = long.Parse(h.TrimStart('+', '-'), Culture) * TimeSpan.TicksPerHour + long.Parse(m, Culture) * TimeSpan.TicksPerMinute + (long)(decimal.Parse(s, Culture) * TimeSpan.TicksPerSecond);
                ticks += h.StartsWith('-') ? -part : part;
            }
            else throw new InvalidCastException($"A TimeSpan cannot hold {text}. GetString can read it.");
        }
        return new TimeSpan(ticks);
    }

    /// <summary>The items of an array with one dimension.</summary>
    public static Array ReadArray(uint item, Type type, string text)
    {
        var items = new List<string?>();
        if (!text.StartsWith('{')) throw new InvalidCastException($"The array {text} does not begin at 1. GetString can read it.");
        for (var i = 1; i < text.Length - 1; i++)
        {
            if (text[i] == '{') throw new InvalidCastException("The array has several dimensions. GetString can read it.");
            var part = new StringBuilder();
            var isQuoted = text[i] == '"';
            if (isQuoted)
            {
                for (i++; text[i] != '"'; i++) part.Append(text[i] == '\\' ? text[++i] : text[i]);
                i++;
            }
            else
                for (; i < text.Length - 1 && text[i] != ','; i++) part.Append(text[i]);
            items.Add(!isQuoted && part.ToString() == "NULL" ? null : part.ToString());
        }
        var array = Array.CreateInstance(type, items.Count);
        for (var i = 0; i < items.Count; i++)
            if (items[i] is { } found) array.SetValue(Convert(Read(item, found), Nullable.GetUnderlyingType(type) ?? type), i);
            else if (type.IsValueType && Nullable.GetUnderlyingType(type) == null)
                throw new InvalidCastException($"The array contains NULL. GetFieldValue<{type.Name}?[]> can read it.");
        return array;
    }

    /// <summary>The number of an array's items, 0 for other types.</summary>
    public static uint ItemOf(uint oid) => Types.FirstOrDefault(t => t.Array == oid).Oid;

    /// <summary>Only what loses nothing.</summary>
    public static object Convert(object value, Type type)
    {
        if (type.IsInstanceOfType(value)) return value;
        if (type.IsEnum)
            return value is string name ? Enum.Parse(type, name, true) : Enum.ToObject(type, Convert(value, Enum.GetUnderlyingType(type)));
        switch (value)
        {
            case DateTime d when type == typeof(DateOnly): return DateOnly.FromDateTime(d);
            case DateTime { Kind: DateTimeKind.Utc } d when type == typeof(DateTimeOffset): return new DateTimeOffset(d);
            case DateTime d when type == typeof(DateTimeOffset) && (d == DateTime.MaxValue || d == DateTime.MinValue): return new DateTimeOffset(d, TimeSpan.Zero);
            case TimeSpan t when type == typeof(TimeOnly): return TimeOnly.FromTimeSpan(t);
            case string s when type == typeof(Guid): return Guid.Parse(s);
            case string { Length: 1 } s when type == typeof(char): return s[0];
            case short or int or long or float or double or decimal when Type.GetTypeCode(type) is >= TypeCode.SByte and <= TypeCode.Decimal:
                var number = System.Convert.ChangeType(value, type, Culture);
                // A fraction would be rounded away.
                if (value is short or int or long || type == typeof(float) || type == typeof(double) || type == typeof(decimal)
                    || System.Convert.ToDecimal(number, Culture) == System.Convert.ToDecimal(value, Culture)) return number;
                break;
        }
        throw new InvalidCastException($"{value} ({value.GetType().Name}) cannot be read as {type.Name}.");
    }
}
