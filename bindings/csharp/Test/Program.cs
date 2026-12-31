// Tests of the C# library, without a test framework. Run: dotnet run -c Release --project bindings/csharp/Test
using System.Data;
using System.Data.Common;
using System.Diagnostics;
using DovetailDB;

// Mistakes with time zones are not seen where the local time is UTC. This works on Linux and macOS.
if (Environment.GetEnvironmentVariable("TZ") is null or "")
{
    Environment.SetEnvironmentVariable("TZ", "Europe/Istanbul");
    TimeZoneInfo.ClearCachedData();
}
Console.WriteLine($"Time zone {TimeZoneInfo.Local.Id}");
var folder = Directory.CreateTempSubdirectory("dovetail_cs_");
var file = Path.Combine(folder.FullName, "a.dtdb");
var source = $"Data Source={file}";
var failed = 0;

void Test(string name, Action body)
{
    try
    {
        body();
        Console.WriteLine($"ok      {name}");
    }
    catch (Exception e)
    {
        failed++;
        Console.WriteLine($"FAILED  {name}\n{e}");
    }
}

static string Show(object? value) => value switch
{
    null => "null",
    byte[] b => Convert.ToHexString(b),
    string s => $"'{s}'",
    DateTime d => $"{d:yyyy-MM-dd HH:mm:ss.ffffff} {d.Kind}",
    System.Collections.IEnumerable list => $"[{string.Join(", ", list.Cast<object?>().Select(Show))}]",
    IFormattable f => $"{value.GetType().Name} {f.ToString(null, System.Globalization.CultureInfo.InvariantCulture)}",
    _ => $"{value.GetType().Name} {value}",
};

static void Same(object? expected, object? actual, string what = "")
{
    if (Show(expected) != Show(actual)) throw new Exception($"{what} expected {Show(expected)}, got {Show(actual)}");
}

static T Throws<T>(Action body, string part = "") where T : Exception
{
    try { body(); }
    catch (T e) when (e.Message.Contains(part)) { return e; }
    throw new Exception($"no {typeof(T).Name} with '{part}'");
}

static void SqlError(string code, Action body) => Same(code, Throws<DovetailException>(body).SqlState);

DovetailConnection Open(string? text = null)
{
    var c = new DovetailConnection(text ?? source);
    c.Open();
    return c;
}

static DovetailCommand Command(DovetailConnection c, string sql, params (string, object?)[] values)
{
    var command = c.CreateCommand();
    command.CommandText = sql;
    foreach (var (name, value) in values) command.Parameters.AddWithValue(name, value);
    return command;
}

static int Run(DovetailConnection c, string sql, params (string, object?)[] values)
{
    using var command = Command(c, sql, values);
    return command.ExecuteNonQuery();
}

static object? One(DovetailConnection c, string sql, params (string, object?)[] values)
{
    using var command = Command(c, sql, values);
    return command.ExecuteScalar();
}

Test("open, rows changed, close", () =>
{
    using var c = Open();
    Same(-1, Run(c, "CREATE TABLE t (id INT PRIMARY KEY, name TEXT)"));
    Same(2, Run(c, "INSERT INTO t VALUES (1, 'a'), (2, 'b')"));
    Same(0, Run(c, "UPDATE t SET name = 'x' WHERE id = 9"));
    Same(-1, Run(c, "SELECT * FROM t"));
    Same(3, Run(c, "UPDATE t SET name = 'c'; DELETE FROM t WHERE id = 1"));
    Same(ConnectionState.Open, c.State);
    c.Close();
    c.Close();
    Same(ConnectionState.Closed, c.State);
    Throws<InvalidOperationException>(() => Run(c, "SELECT 1"), "not open");
});

Test("every type goes in and comes out", () =>
{
    using var c = Open();
    Run(c, """
        CREATE TYPE mood AS ENUM ('ok', 'bad');
        CREATE TABLE types (a bool, b smallint, c int, d bigint, e real, f double precision, g numeric(20,5), h text, i varchar(9), j bytea,
            k date, l time, m timestamp, n timestamptz, o interval, p uuid, q jsonb, r int[], s text[], t mood, u char(3))
        """);
    var id = Guid.NewGuid();
    var utc = new DateTime(2026, 12, 29, 21, 30, 15, DateTimeKind.Utc).AddTicks(1234560);
    var plain = DateTime.SpecifyKind(utc, DateTimeKind.Unspecified);
    object[] values =
    [
        true, (short)-5, 7, long.MaxValue, 0.1f, 1.0 / 3, 12345.67891m, "çğİ 'x' \"y\" \\", "", new byte[] { 0, 255, 7 },
        new DateTime(2026, 2, 28), new TimeSpan(0, 23, 59, 58, 123), plain, utc, new TimeSpan(-3, -4, -5, -6, -7), id, "{\"a\": [1, null]}",
        new[] { 3, -4 }, new[] { "x,\"y\\", "NULL", "" }, "ok", "ab ",
    ];
    using var insert = c.CreateCommand();
    insert.CommandText = $"INSERT INTO types VALUES ({string.Join(", ", values.Select((_, i) => "@p" + i))})";
    for (var i = 0; i < values.Length; i++) insert.Parameters.AddWithValue("@p" + i, values[i]);
    Same(1, insert.ExecuteNonQuery());
    foreach (DovetailParameter p in insert.Parameters) p.Value = DBNull.Value;
    Same(1, insert.ExecuteNonQuery());
    using var reader = Command(c, "SELECT * FROM types ORDER BY a NULLS LAST").ExecuteReader();
    reader.Read();
    for (var i = 0; i < values.Length; i++)
    {
        Same(values[i], reader.GetValue(i), reader.GetName(i));
        if (reader.GetFieldType(i) != values[i].GetType()) throw new Exception($"{reader.GetName(i)}: {reader.GetFieldType(i)}");
    }
    Same("numeric(20,5)", reader.GetDataTypeName(6));
    Same("mood", reader.GetDataTypeName(19));
    Same(new DateOnly(2026, 2, 28), reader.GetFieldValue<DateOnly>(10));
    Same(new TimeOnly(23, 59, 58, 123), reader.GetFieldValue<TimeOnly>(11));
    Same(new DateTimeOffset(utc), reader.GetFieldValue<DateTimeOffset>(13));
    Same(new int?[] { 3, -4 }, reader.GetFieldValue<int?[]>(17));
    Same((ConsoleColor)7, reader.GetFieldValue<ConsoleColor>(2));
    Same(7, reader.GetInt32(2));
    Same((byte)7, reader.GetByte(2));
    Same(7L, reader.GetInt64(2));
    Same(7m, reader.GetDecimal(2));
    Same(12345.67891, reader.GetDouble(6));
    Throws<OverflowException>(() => reader.GetInt32(3));
    Throws<InvalidCastException>(() => reader.GetFieldValue<int>(6), "cannot be read");
    Throws<InvalidCastException>(() => reader.GetInt32(7));
    Same("2026-12-29 21:30:15.123456+00", reader.GetString(13));
    reader.Read();
    for (var i = 0; i < values.Length; i++) Same(DBNull.Value, reader.GetValue(i));
    Same(null, reader.GetFieldValue<int?>(2));
    Throws<InvalidCastException>(() => reader.GetInt32(2), "NULL");
    Throws<InvalidCastException>(() => reader.GetString(7), "NULL");
    Same(false, reader.Read());
    Throws<InvalidOperationException>(() => reader.GetValue(0), "not on a row");
});

Test("values that are special", () =>
{
    using var c = Open();
    Same(DateTime.MaxValue, One(c, "SELECT 'infinity'::timestamp"));
    Same("infinity", One(c, "SELECT (@d::timestamptz)::text", ("d", DateTime.MaxValue)));
    Same(double.NaN, One(c, "SELECT 'NaN'::float8"));
    Same(double.NegativeInfinity, One(c, "SELECT @x::float8", ("x", double.NegativeInfinity)));
    Same(1e-300, One(c, "SELECT @x", ("x", 1e-300)));
    Same(79228162514264337593543950335m, One(c, "SELECT @x", ("x", decimal.MaxValue)));
    Throws<OverflowException>(() => One(c, "SELECT 1e40::numeric"), "GetString");
    Same("18446744073709551615", One(c, "SELECT @x::text", ("x", ulong.MaxValue)));
    Throws<InvalidCastException>(() => One(c, "SELECT interval '1 month'"), "1 mon");
    Same(TimeSpan.FromHours(50), One(c, "SELECT interval '2 days 2 hours'"));
    Same(TimeSpan.FromTicks(-15_000_000), One(c, "SELECT interval '-1.5 seconds'"));
    Throws<InvalidCastException>(() => One(c, "SELECT ARRAY[1, NULL]"), "GetFieldValue");
    using var reader = Command(c, "SELECT ARRAY[1, NULL], '{}'::int[], ARRAY[[1,2],[3,4]], ''::bytea").ExecuteReader();
    reader.Read();
    Same(new int?[] { 1, null }, reader.GetFieldValue<int?[]>(0));
    Same(Array.Empty<int>(), reader.GetValue(1));
    Throws<InvalidCastException>(() => reader.GetValue(2), "dimensions");
    Same("{{1,2},{3,4}}", reader.GetString(2));
    Same(Array.Empty<byte>(), reader.GetValue(3));
    var local = new DateTime(2026, 7, 1, 12, 0, 0, DateTimeKind.Local);
    Run(c, "CREATE TEMP TABLE times (a timestamp, b timestamptz); INSERT INTO times VALUES (@d, @d)", ("d", local));
    Same(DateTime.SpecifyKind(local, DateTimeKind.Unspecified), One(c, "SELECT a FROM times"));
    Same(local.ToUniversalTime(), One(c, "SELECT b FROM times"));
});

Test("parameters have the types of their values", () =>
{
    using var c = Open();
    Same("ab", One(c, "SELECT left('abc', @n)", ("n", 2)));
    Same(7.5m, One(c, "SELECT 5 * @rate", ("rate", 1.5m)));
    Same(new DateTime(2026, 1, 3), One(c, "SELECT @d + @n", ("d", new DateOnly(2026, 1, 1)), ("n", 2)));
    Same(2L, One(c, "SELECT count(*) FROM generate_series(1, 5) g WHERE g = ANY(@ids)", ("ids", new List<int> { 2, 4, 9 })));
    Same(1L, One(c, "SELECT count(*) FROM (SELECT 1 LIMIT @n OFFSET @o) s", ("n", 1), ("o", 0)));
    Same(DBNull.Value, One(c, "SELECT @x", ("x", null)));
    Same(true, One(c, "SELECT @x IS NULL OR 1 = @x", ("x", null)));
    Same("friday", One(c, "SELECT CASE @day WHEN 5 THEN 'friday' END", ("day", DayOfWeek.Friday)));
    using var command = c.CreateCommand();
    command.CommandText = "SELECT @doc -> 'a'";
    command.Parameters.Add(new DovetailParameter("doc", "{\"a\": 1}") { DataTypeName = "jsonb" });
    Same("1", command.ExecuteScalar());
    Throws<NotSupportedException>(() => One(c, "SELECT @x", ("x", new object())));
});

Test("names of parameters", () =>
{
    using var c = Open();
    // Case, several times, the three ways to write one, and what only looks like a parameter
    Same(6, One(c, "SELECT @A + @a + :b", ("@a", 2), (":b", 2)));
    Same(3, One(c, "SELECT $1 + $2", ("", 1), ("", 2)));
    Same(true, One(c, "SELECT 1<@b", ("b", 2)));
    Same("@a :a $1 ; --", One(c, "SELECT '@a :a $1 ; --' /* @a ; /* ' */ */ -- @a ; '", ("a", 1)));
    Same("it's @a", One(c, """SELECT E'it\'s @a'""", ("a", 1)));
    Same("$1 ' ;", One(c, "SELECT $x$$1 ' ;$x$", ("a", 1)));
    Same(5, One(c, "SELECT \"@a;\" FROM (SELECT @a) s(\"@a;\")", ("a", 5)));
    Same(true, One(c, "SELECT '{\"a\":1}'::jsonb @> @a", ("a", "{\"a\":1}")));
    Same(new[] { 1, 2 }, One(c, "SELECT (ARRAY[1,2,3])[1:n] FROM (SELECT 2) s(n)"));
    Same(2, One(c, "SELECT 1::int + :int", ("int", 1)));
    Throws<InvalidOperationException>(() => One(c, "SELECT @missing"), "@missing");
    Throws<InvalidOperationException>(() => One(c, "SELECT $2", ("", 1)), "$2");
    Throws<ArgumentException>(() => One(c, "SELECT 1\0, 2"), "NUL");
    Throws<ArgumentException>(() => One(c, "SELECT @a", ("a", "x\0y")), "NUL");
    // The type of a value changes between two runs.
    using var command = Command(c, "SELECT @x", ("x", 1));
    Same(1, command.ExecuteScalar());
    command.Parameters["x"].Value = 1.5m;
    Same(1.5m, command.ExecuteScalar());
});

Test("several statements and results", () =>
{
    using var c = Open();
    using var command = Command(c, """
        CREATE TABLE many (id INT PRIMARY KEY);
        CREATE TRIGGER many_log AFTER INSERT ON many FOR EACH ROW BEGIN DELETE FROM many WHERE id < 0; DELETE FROM many WHERE id < -1; END;
        INSERT INTO many VALUES (@a), (@b); ; -- nothing
        SELECT id FROM many ORDER BY id; SELECT 'x' WHERE false; INSERT INTO many VALUES (3) RETURNING id; INSERT INTO many VALUES (4)
        """, ("b", 2), ("a", 1));
    using (var reader = command.ExecuteReader())
    {
        Same(true, reader.HasRows);
        Same(true, reader.Read());
        Same(1, reader[0]);
        Same(true, reader.NextResult());
        Same((false, false, 1), (reader.HasRows, reader.Read(), reader.FieldCount));
        Same(true, reader.NextResult());
        Same(true, reader.Read());
        Same(3, reader["ID"]);
        Same(3, reader.RecordsAffected);
        Throws<InvalidOperationException>(() => command.ExecuteReader(), "still open");
        // Two commands at the same time on one connection
        Same(3L, One(c, "SELECT count(*) FROM many"));
    }
    // The last one ran when the reader was closed.
    Same(4L, One(c, "SELECT count(*) FROM many"));
    SqlError("23505", () => Run(c, "INSERT INTO many VALUES (5); INSERT INTO many VALUES (5); INSERT INTO many VALUES (6)"));
    Same(5, One(c, "SELECT max(id) FROM many"));
    Throws<InvalidOperationException>(() => Run(c, " -- nothing"), "no statement");
});

Test("transactions", () =>
{
    using var c = Open();
    using var other = Open();
    Run(c, "CREATE TABLE tx (id INT PRIMARY KEY)");
    long Count(DovetailConnection from) => (long)One(from, "SELECT count(*) FROM tx")!;
    using (var t = c.BeginTransaction())
    {
        Run(c, "INSERT INTO tx VALUES (1)");
        Same((1L, 0L), (Count(c), Count(other)));
        Throws<InvalidOperationException>(() => c.BeginTransaction());
        t.Commit();
        Throws<InvalidOperationException>(() => t.Commit(), "ended");
    }
    Same(1L, Count(other));
    using (c.BeginTransaction()) Run(c, "INSERT INTO tx VALUES (2)");
    Same(1L, Count(c));
    using (var t = c.BeginTransaction())
    {
        Run(c, "INSERT INTO tx VALUES (2)");
        t.Save("a \"b\"");
        SqlError("23505", () => Run(c, "INSERT INTO tx VALUES (2)"));
        SqlError("25P02", () => Count(c));
        t.Rollback("a \"b\"");
        Run(c, "INSERT INTO tx VALUES (3)");
        t.Commit();
    }
    Same(3L, Count(other));
    using (var t = c.BeginTransaction())
    {
        SqlError("23505", () => Run(c, "INSERT INTO tx VALUES (4), (2)"));
        SqlError("25P02", t.Commit);
    }
    Same(3L, Count(c));
    using (var t = c.BeginTransaction(IsolationLevel.RepeatableRead))
    {
        Count(c);
        Run(other, "INSERT INTO tx VALUES (5)");
        Same((3L, 4L), (Count(c), Count(other)));
        Run(other, "UPDATE tx SET id = 6 WHERE id = 5");
        Run(other, "UPDATE tx SET id = 7 WHERE id = 3");
        Same(true, Throws<DovetailException>(() => Run(c, "DELETE FROM tx WHERE id = 3")).IsTransient);
    }
    var lost = c.BeginTransaction();
    Run(c, "DELETE FROM tx");
    c.Close();
    Same(null, lost.Connection);
    Same(4L, Count(other));
});

Test("connections in several threads", () =>
{
    using (var c = Open()) Run(c, "CREATE TABLE par (id SERIAL PRIMARY KEY, n INT)");
    var threads = Enumerable.Range(0, 8).Select(n => Task.Run(() =>
    {
        for (var i = 0; i < 50; i++)
        {
            using var c = Open();
            using var t = c.BeginTransaction();
            Run(c, "INSERT INTO par (n) VALUES (@n)", ("n", n));
            if (i % 5 == 0) t.Rollback(); else t.Commit();
        }
    })).ToArray();
    Task.WaitAll(threads);
    using var all = Open();
    Same(320L, One(all, "SELECT count(*) FROM par"));
});

Test("connections that were forgotten", () =>
{
    static void Forget(string source)
    {
        var c = new DovetailConnection(source);
        c.Open();
        var command = new DovetailCommand("SELECT * FROM generate_series(1, 100000)", c);
        command.ExecuteReader().Read();
    }
    var path = Path.Combine(folder.FullName, "forgotten.dtdb");
    for (var i = 0; i < 20; i++) Forget($"Data Source={path};Pooling=False");
    for (var i = 0; i < 3; i++)
    {
        GC.Collect();
        GC.WaitForPendingFinalizers();
    }
    // Nobody holds it anymore.
    File.Move(path, path + ".moved");
});

Test("the file stays open for later connections", () =>
{
    var path = Path.Combine(folder.FullName, "pool.dtdb");
    var text = $"Data Source={path}";
    Open(text).Close();
    var timer = Stopwatch.StartNew();
    for (var i = 0; i < 1000; i++) Open(text).Close();
    Console.WriteLine($"        opening and closing takes {timer.Elapsed.TotalMicroseconds / 1000:F1} µs");
    Throws<InvalidOperationException>(() => Open(text + ";Synchronous=Normal"), "other options");
    DovetailConnection.ClearAllPools();
    using (var c = Open(text + ";Synchronous=Normal;Pooling=False")) Same(1, One(c, "SELECT 1"));
    File.Delete(path);
});

Test("encryption and errors of opening", () =>
{
    var path = Path.Combine(folder.FullName, "secret.dtdb");
    var text = $"Data Source={path};Pooling=False;Encryption Key=";
    using (var c = Open(text + new string('a', 64))) Run(c, "CREATE TABLE s (id INT)");
    Throws<DovetailException>(() => Open(text + new string('b', 64)));
    Throws<DovetailException>(() => Open(text + "12"));
    using (var c = Open(text + new string('a', 64))) Same(0L, One(c, "SELECT count(*) FROM s"));
    Throws<DovetailException>(() => Open($"Data Source={Path.Combine(folder.FullName, "missing", "x.dtdb")}"));
    Throws<InvalidOperationException>(() => Open(""), "Data Source");
    Throws<ArgumentException>(() => Open("Data Source=x;Sync=1"), "Sync");
    Throws<ArgumentException>(() => Open("Data Source=x;Cache Pages=1"), "Cache Pages");
});

Test("a time limit", () =>
{
    using var c = Open();
    var slow = Command(c, "SELECT count(*) FROM generate_series(1, 3000000000)");
    slow.CommandTimeout = 1;
    SqlError("57014", () => slow.ExecuteScalar());
    Same("0", One(c, "SHOW statement_timeout"));
    using (var t = c.BeginTransaction())
    {
        SqlError("57014", () => slow.ExecuteScalar());
        SqlError("25P02", () => slow.ExecuteScalar());
    }
    Same("0", One(c, "SHOW statement_timeout"));
    using var limited = Open(source + ";Default Timeout=1");
    SqlError("57014", () => One(limited, "SELECT pg_sleep(5)"));
});

Test("cancel", () =>
{
    using var c = Open();
    const string Long = "SELECT count(*) FROM generate_series(1, 30000000000)";
    void Later(DovetailCommand command, Action run)
    {
        var other = Task.Run(() => { Thread.Sleep(200); command.Cancel(); });
        SqlError("57014", run);
        other.Wait();
    }
    var slow = Command(c, Long);
    // Nothing runs yet.
    slow.Cancel();
    Later(slow, () => slow.ExecuteScalar());
    slow.CommandTimeout = 100;
    Later(slow, () => slow.ExecuteNonQuery());
    Same("0", One(c, "SHOW statement_timeout"));
    // The first rows come at once, and then none for a long time.
    var rows = Command(c, "SELECT g FROM generate_series(1, 30000000000) g WHERE g <= 3000");
    Later(rows, () => { using var reader = rows.ExecuteReader(); while (reader.Read()) { } });
    // Closing the reader does not run the statements behind.
    var two = Command(c, "SELECT 1; " + Long);
    using (var reader = two.ExecuteReader())
    {
        Same(true, reader.Read());
        two.Cancel();
    }
    using (var stop = new CancellationTokenSource(200))
    {
        var canceled = false;
        try { slow.ExecuteScalarAsync(stop.Token).GetAwaiter().GetResult(); }
        catch (Exception e) when (e is DovetailException { SqlState: "57014" } or OperationCanceledException) { canceled = true; }
        Same(true, canceled);
    }
    using (var t = c.BeginTransaction())
    {
        Later(slow, () => slow.ExecuteScalar());
        SqlError("25P02", () => One(c, "SELECT 1"));
    }
    Same(1, One(c, "SELECT 1"));
    c.Close();
    slow.Cancel();
});

Test("DataTable, async and the general interface", () =>
{
    using DbConnection c = DovetailFactory.Instance.CreateConnection()!;
    c.ConnectionString = source;
    c.OpenAsync().Wait();
    using var command = c.CreateCommand();
    command.CommandText = "SELECT g AS id, 'n' || g AS name, NULL::date AS day FROM generate_series(1, 3000) g WHERE g > @from";
    var p = command.CreateParameter();
    (p.ParameterName, p.Value, p.DbType) = ("from", 1000, DbType.Int32);
    command.Parameters.Add(p);
    var table = new DataTable();
    using (var reader = command.ExecuteReaderAsync().Result) table.Load(reader);
    Same((2000, 3), (table.Rows.Count, table.Columns.Count));
    Same("n3000", table.Rows[1999]["name"]);
    Same(typeof(DateTime).Name, table.Columns["day"]!.DataType.Name);
    command.CommandText = "SELECT 1";
    using (command.ExecuteReader(CommandBehavior.CloseConnection)) { }
    Same(ConnectionState.Closed, c.State);
});

if (args.Contains("speed"))
{
    using var c = Open();
    Run(c, "CREATE TABLE speed (id BIGINT PRIMARY KEY, name TEXT, n INT)");
    using var insert = Command(c, "INSERT INTO speed VALUES (@id, @name, @n)", ("id", 0L), ("name", ""), ("n", 0));
    var timer = Stopwatch.StartNew();
    using (var t = c.BeginTransaction())
    {
        for (var i = 0; i < 100_000; i++)
        {
            insert.Parameters[0].Value = (long)i;
            insert.Parameters[1].Value = "name " + i;
            insert.Parameters[2].Value = i % 100;
            insert.ExecuteNonQuery();
        }
        t.Commit();
    }
    Console.WriteLine($"        insert, one command:      {100_000 / timer.Elapsed.TotalSeconds:F0}/s");
    foreach (var (name, value) in new (string, Func<int, object>)[] { ("long", i => (long)i), ("int", i => i) })
    {
        using var read = Command(c, "SELECT name, n FROM speed WHERE id = @id", ("id", value(0)));
        timer.Restart();
        for (var i = 0; i < 100_000; i++)
        {
            read.Parameters[0].Value = value(i * 7 % 100_000);
            using var reader = read.ExecuteReader();
            reader.Read();
            reader.GetString(0);
        }
        Console.WriteLine($"        read by key ({name}):       {100_000 / timer.Elapsed.TotalSeconds:F0}/s");
    }
    timer.Restart();
    for (var i = 0; i < 50_000; i++) One(c, "SELECT name FROM speed WHERE id = @id", ("id", (long)i));
    Console.WriteLine($"        read, a new command each: {50_000 / timer.Elapsed.TotalSeconds:F0}/s");
    timer.Restart();
    using (var reader = Command(c, "SELECT * FROM speed").ExecuteReader())
        while (reader.Read()) { reader.GetInt64(0); reader.GetString(1); reader.GetInt32(2); }
    Console.WriteLine($"        read all:                 {100_000 / timer.Elapsed.TotalSeconds:F0} rows/s");
}

DovetailConnection.ClearAllPools();
folder.Delete(true);
Console.WriteLine(failed == 0 ? "C# library test PASSED" : $"{failed} FAILED");
return failed == 0 ? 0 : 1;
