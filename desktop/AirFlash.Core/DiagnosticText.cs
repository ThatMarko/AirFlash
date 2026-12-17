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
    private static readonly Regex HeaderLine = new(@"(?i)(?<![""'])\b(Authorization|Proxy-Authorization|Cookie|Set-Cookie)\s*:\s*[^\r\n""\x27]+",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex JsonLabels = new("(?i)(\"" + "(?:" + KeyPattern + ")" + @"""\s*:\s*)(""(?:\\.|[^""\\])*""|[0-9]+)",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex TextLabels = new("(?i)(?<![A-Za-z0-9])((?:" + KeyPattern + @"))\s*[:=]\s*(""[^""\r\n]*""|[^\s,;""\x27]+)",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex AuthScheme = new(@"(?i)\b(Bearer|Basic|Digest|Negotiate|NTLMSSP?|OAuth2?)\s+[^\s,;""']+",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex QuotedPath = new(@"""[^""\r\n]*[A-Za-z]:[\\/][^""\r\n]*""",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex WindowsPath = new(@"(?<![A-Za-z0-9])[A-Za-z]:\\[^\s""'<>|]+",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex UncPath = new(@"(?<![A-Za-z0-9])\\\\[^\s""'<>|]+",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex UnixPath = new(@"(?<![A-Za-z0-9])/(?:srv|var|etc|opt|home|Users|tmp|private|root|mnt)/[^\s""'<>|]+",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);

    public static string Protect(string text)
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
