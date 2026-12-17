using System.Text.Json;
using System.Text.RegularExpressions;
namespace AirFlash.Core;

public static class DiagnosticText
{
    private static readonly (string Escaped, string Raw)[] ProfileFolders = new[]
        {
            Environment.SpecialFolder.UserProfile,
            Environment.SpecialFolder.ApplicationData,
            Environment.SpecialFolder.LocalApplicationData,
        }
        .Select(Environment.GetFolderPath)
        .Where(path => path.Length > 0)
        .Select(path => (Escaped: path.Replace("\\", "\\\\"), Raw: path))
        .ToArray();
    private const string KeyPattern = @"(?:(?:access|api|private|public|session|client|refresh|secret|auth|oauth|bearer|user|account|pairing|setup|service)[_-]?)?(?:tokens?|keys?|secrets?|passwords?|passwd|pwd|passcodes?|pins?|pincodes?|passphrases?|credentials?|cookie|authorization)|(?:pairing|setup)[_-]?code";
    private static readonly Regex SecretKey = new(@"\A(?:" + KeyPattern + @"|proxy-authorization|set-cookie)\z",
        RegexOptions.IgnoreCase | RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex HeaderLine = new(@"(?i)(?<![""'])\b(Authorization|Proxy-Authorization|Cookie|Set-Cookie)\s*:\s*[^\r\n""\x27]+",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex JsonLabels = new("(?i)(\"" + "(?:" + KeyPattern + ")" + @"""\s*:\s*)(""(?:\\.|[^""\\])*""?|[-+0-9.eE]+|[\[{][^\r\n]*)",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex TextLabels = new("(?i)(?<![A-Za-z0-9])((?:" + KeyPattern + @"))\s*[:=]\s*(""(?:\\.|[^""\\\r\n])*""?|'(?:\\.|[^'\\\r\n])*'?|[^\s,;""\x27]+)",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex AuthScheme = new(@"(?i)\b(Bearer|Basic|Digest|Negotiate|NTLMSSP?|OAuth2?)\s+[^\s,;""']+",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex QuotedPath = new(@"""[^""\r\n]*[A-Za-z]:[\\/][^""\r\n]*""",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex WindowsPath = new(@"(?<![A-Za-z0-9])[A-Za-z]:[\\/][^\s""'<>|]+",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex UncPath = new(@"(?<![A-Za-z0-9])\\\\[^\s""'<>|]+",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex UnixPath = new(@"(?<![A-Za-z0-9])/(?:srv|var|etc|opt|home|Users|tmp|private|root|mnt)/[^\s""'<>|]+",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);

    public static string Protect(string text)
    {
        var start = text.AsSpan().TrimStart();
        if (start is ['{', ..] || (start is ['[', ..]
            && start[1..].TrimStart() is ['{' or '[' or '"' or 't' or 'f' or 'n' or '-' or >= '0' and <= '9', ..]))
        {
            try
            {
                using var document = JsonDocument.Parse(text);
                return ProtectJson(document.RootElement, ProtectText);
            }
            catch (Exception error) when (error is JsonException or InvalidOperationException or ArgumentException)
            {
                // Bounded stderr can end inside a nested credential or an escaped
                // key. Partial JSON cannot safely be scrubbed one line at a time.
                return WindowsPath.IsMatch(text) || UncPath.IsMatch(text) || UnixPath.IsMatch(text)
                    ? "[redacted] [user-path]" : "[redacted]";
            }
        }
        return ProtectText(text);
    }

    // Match decoded property names and discard the complete value, including arrays
    // and objects. Editing serialized JSON can leave nested secrets or invalid output.
    internal static string ProtectJson(JsonElement root, Func<string, string> protect)
    {
        using var buffer = new MemoryStream();
        using (var writer = new Utf8JsonWriter(buffer)) Write(writer, root);
        return System.Text.Encoding.UTF8.GetString(buffer.ToArray());

        void Write(Utf8JsonWriter writer, JsonElement value)
        {
            switch (value.ValueKind)
            {
                case JsonValueKind.Object:
                    writer.WriteStartObject();
                    foreach (var property in value.EnumerateObject())
                    {
                        writer.WritePropertyName(property.Name);
                        if (SecretKey.IsMatch(property.Name)) writer.WriteStringValue("[redacted]");
                        else Write(writer, property.Value);
                    }
                    writer.WriteEndObject();
                    break;
                case JsonValueKind.Array:
                    writer.WriteStartArray();
                    foreach (var item in value.EnumerateArray()) Write(writer, item);
                    writer.WriteEndArray();
                    break;
                case JsonValueKind.String:
                    var text = value.GetString()!;
                    // A JSON path can contain spaces, so do not redact just its first word.
                    writer.WriteStringValue(WindowsPath.Match(text) is { Success: true, Index: 0 }
                        || UncPath.Match(text) is { Success: true, Index: 0 }
                        || UnixPath.Match(text) is { Success: true, Index: 0 }
                        ? "[user-path]" : protect(text));
                    break;
                default:
                    value.WriteTo(writer);
                    break;
            }
        }
    }

    private static string ProtectText(string text)
    {
        foreach (var (escaped, raw) in ProfileFolders)
        {
            text = text.Replace(escaped, "[user-path]", StringComparison.OrdinalIgnoreCase)
                .Replace(raw, "[user-path]", StringComparison.OrdinalIgnoreCase);
        }
        text = QuotedPath.Replace(text, "\"[user-path]\"");
        text = WindowsPath.Replace(text, "[user-path]");
        text = UncPath.Replace(text, "[user-path]");
        text = UnixPath.Replace(text, "[user-path]");
        text = HeaderLine.Replace(text, "$1: [redacted]");
        text = JsonLabels.Replace(text, "$1\"[redacted]\"");
        text = TextLabels.Replace(text, "$1=[redacted]");
        return AuthScheme.Replace(text, "$1 [redacted]");
    }
}
