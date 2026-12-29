using System.Text;

namespace DovetailDB;

/// <summary>One statement of a command text, with its parameters written as $1, $2 and so on.</summary>
/// <param name="Parameters">For each of them the place in the collection.</param>
/// <param name="CountsRows">Whether it changes rows.</param>
internal sealed record SqlText(string Sql, int[] Parameters, bool CountsRows)
{
    private static bool IsNameStart(char c) => char.IsAsciiLetter(c) || c == '_' || c > 127;
    private static bool IsName(char c) => IsNameStart(c) || char.IsAsciiDigit(c) || c == '$';
    private static bool IsOperator(char c) => "+-*/<>=~!@#%^&|`?".Contains(c);

    /// <summary>
    /// Splits the text at each semicolon that is not inside of a text, a comment or the body of a trigger.
    /// Parameters are @name, :name, or $1 by their place.
    /// </summary>
    public static List<SqlText> Split(string text, DovetailParameterCollection parameters)
    {
        var statements = new List<SqlText>();
        var sql = new StringBuilder();
        var used = new List<int>();
        var words = new StatementWords();
        int i = 0, copied = 0;

        // The end of a part that begins at `i` and goes to `end`, or of the text if it is not there.
        int After(string end, int from) => text.IndexOf(end, from, StringComparison.Ordinal) is var at and >= 0 ? at + end.Length : text.Length;

        void Finish(int end)
        {
            sql.Append(text, copied, end - copied);
            if (words.HasAny) statements.Add(new SqlText(sql.ToString().Trim(), [.. used], words.CountsRows));
            sql.Clear();
            used.Clear();
            words = new StatementWords();
        }

        void Put(int parameter, int end)
        {
            sql.Append(text, copied, i - copied);
            // A parameter has one type in the whole statement. A DateTime may stand for both kinds of timestamps, and
            // with the wrong one it would be off by the time zone.
            var number = parameters[parameter] is { Value: DateTime, SqlType: "" } ? -1 : used.IndexOf(parameter);
            if (number < 0)
            {
                number = used.Count;
                used.Add(parameter);
            }
            var type = parameters[parameter].SqlType;
            sql.Append(type.Length > 0 ? $"(${number + 1}::{type})" : $"${number + 1}");
            copied = i = end;
        }

        while (i < text.Length)
        {
            var c = text[i];
            var next = i + 1 < text.Length ? text[i + 1] : '\0';
            if (char.IsWhiteSpace(c)) i++;
            else if (c == '-' && next == '-') i = After("\n", i);
            else if (c == '/' && next == '*') i = AfterComment(text, i);
            else if (c == ';' && !words.IsInBody)
            {
                Finish(i);
                copied = ++i;
            }
            else if (IsNameStart(c))
            {
                var start = i;
                while (i < text.Length && IsName(text[i])) i++;
                if (i - start == 1 && c is 'e' or 'E' && i < text.Length && text[i] == '\'') i = AfterEscapes(text, i);
                words.Add(text.AsSpan(start, i - start));
            }
            else
            {
                words.HasAny = true;
                var end = i + 1;
                if (c is '@' or ':' && IsNameStart(next))
                {
                    while (end < text.Length && IsName(text[end])) end++;
                    var name = text[(i + 1)..end];
                    var before = i > 0 ? text[i - 1] : ' ';
                    var found = before == c ? -1 : parameters.IndexOf(name);
                    if (found >= 0) Put(found, end);
                    // `a @> b` and `x::int` are no parameters.
                    else if (c == '@' && !IsOperator(before)) throw new InvalidOperationException($"The command has no value for the parameter @{name}.");
                    else i++;
                }
                else if (c == '$' && char.IsAsciiDigit(next))
                {
                    while (end < text.Length && char.IsAsciiDigit(text[end])) end++;
                    if (!int.TryParse(text.AsSpan(i + 1, end - i - 1), out var number) || number < 1 || number > parameters.Count)
                        throw new InvalidOperationException($"The command has no value for the parameter {text[i..end]}.");
                    Put(number - 1, end);
                }
                else if (c == '$')
                {
                    while (end < text.Length && IsName(text[end]) && text[end] != '$') end++;
                    i = end < text.Length && text[end] == '$' ? After(text[i..(end + 1)], end + 1) : i + 1;
                }
                // Two quotes inside stand for one, which is the same as two texts here.
                else if (c is '\'' or '"') i = After(c.ToString(), i + 1);
                else if (char.IsAsciiDigit(c))
                    while (i < text.Length && (IsName(text[i]) || text[i] == '.')) i++;
                else i++;
            }
        }
        Finish(text.Length);
        return statements;
    }

    private static int AfterComment(string text, int i)
    {
        var depth = 0;
        do
        {
            if (string.CompareOrdinal(text, i, "/*", 0, 2) == 0) (depth, i) = (depth + 1, i + 2);
            else if (string.CompareOrdinal(text, i, "*/", 0, 2) == 0) (depth, i) = (depth - 1, i + 2);
            else i++;
        } while (depth > 0 && i < text.Length);
        return Math.Min(i, text.Length);
    }

    /// <summary>After a text such as E'it\'s'.</summary>
    private static int AfterEscapes(string text, int quote)
    {
        for (var i = quote + 1; i < text.Length; i++)
            if (text[i] == '\\') i++;
            else if (text[i] == '\'')
            {
                if (i + 1 >= text.Length || text[i + 1] != '\'') return i + 1;
                i++;
            }
        return text.Length;
    }

    /// <summary>What the words of a statement tell. The body of a trigger has statements of its own.</summary>
    private struct StatementWords
    {
        private bool isCreate, isTrigger, isWith;
        private int blocks, cases;
        public bool HasAny, CountsRows;
        public readonly bool IsInBody => blocks > 0;

        public void Add(ReadOnlySpan<char> word)
        {
            static bool Is(ReadOnlySpan<char> a, string b) => a.Equals(b, StringComparison.OrdinalIgnoreCase);
            var changes = Is(word, "INSERT") || Is(word, "UPDATE") || Is(word, "DELETE") || Is(word, "MERGE") || Is(word, "COPY");
            if (!HasAny)
            {
                (isCreate, isWith, CountsRows, HasAny) = (Is(word, "CREATE"), Is(word, "WITH"), changes, true);
                return;
            }
            CountsRows |= isWith && changes;
            if (isTrigger)
            {
                if (Is(word, "BEGIN")) blocks++;
                else if (Is(word, "CASE")) cases++;
                else if (Is(word, "END"))
                {
                    if (cases > 0) cases--;
                    else if (blocks > 0) blocks--;
                }
                return;
            }
            isTrigger = isCreate && Is(word, "TRIGGER");
            isCreate = isCreate && (Is(word, "OR") || Is(word, "REPLACE") || Is(word, "TEMP") || Is(word, "TEMPORARY"));
        }
    }
}
