using System.Globalization;
using System.Net;
using System.Text;
using System.Text.Json;
using System.Text.RegularExpressions;
using AirFlash.Core;
using Xunit;
namespace AirFlash.Tests;

// This fixture changes process-wide localization and must run without other collections.
[CollectionDefinition("Localization", DisableParallelization = true)]
public sealed class LocalizationCollection;

[Collection("Localization")]
public sealed class LocalizationTests
{
    [Theory]
    [InlineData("zh-CN", "zh")]
    [InlineData("zh-TW", "zh-TW")]
    [InlineData("zh-HK", "zh-TW")]
    [InlineData("zh-MO", "zh-TW")]
    [InlineData("ZH-hans", "zh")]
    [InlineData("de-DE", "de")]
    [InlineData("de-AT", "de")]
    [InlineData("de-CH", "de")]
    [InlineData("DE", "de")]
    [InlineData("es-ES", "es")]
    [InlineData("es-MX", "es")]
    [InlineData("es-419", "es")]
    [InlineData("ES", "es")]
    [InlineData("en-GB", "en")]
    [InlineData("nl-NL", "en")]
    [InlineData("", "en")]
    public void SelectsSupportedLanguageOrEnglishFallback(string preference, string expected)
        => Assert.Equal(expected, L.SelectLanguage([preference]));

    [Fact]
    public void RespectsUserPreferenceOrder()
    {
        Assert.Equal("en", L.SelectLanguage(["en-US", "zh-CN"]));
        Assert.Equal("zh-TW", L.SelectLanguage(["nl-NL", "zh-TW", "en-US"]));
        Assert.Equal("zh", L.SelectLanguage(["nl-NL", "zh-CN", "en-US"]));
        Assert.Equal("de", L.SelectLanguage(["nl-NL", "de-CH", "en-US"]));
        Assert.Equal("es", L.SelectLanguage(["nl-NL", "es-ES", "en-US"]));
        Assert.Equal("en", L.SelectLanguage(["en-US", "de-DE"]));
        Assert.Equal("en", L.SelectLanguage([]));
    }

    [Fact]
    public void EnglishWorksWithoutInitializationAndUnknownMessagesRemainIntact()
    {
        Assert.Equal("Settings…", L.Get("Settings…"));
        Assert.Equal("Unknown engine detail", L.Get("Unknown engine detail"));
        Assert.Equal("HomePod stereo · 2/2", L.Format("HomePod stereo · {0}/2", 2));
    }

    [Fact]
    public void HomeAccessGuidanceUsesEveryEmbeddedTranslation()
    {
        const string key = "In the Home app, set speaker access to “Everyone,” then try again.";
        var expected = new Dictionary<string, string>
        {
            ["zh"] = "请在家庭App中，将扬声器访问权限设置为所有人，然后重试。",
            ["zh-TW"] = "請在「家庭」App 中，將揚聲器存取權限設為「所有人」，然後再試一次。",
            ["de"] = "Legen Sie in der Home-App den Lautsprecherzugriff auf „Alle“ fest, und versuchen Sie es dann erneut.",
            ["es"] = "En la app Casa, establece el acceso a los altavoces en «Todos» y vuelve a intentarlo."
        };
        foreach (var (resource, language) in new[] { ("zh", "zh-CN"), ("zh-TW", "zh-TW"), ("de", "de-DE"), ("es", "es-ES") })
        {
            using var stream = typeof(L).Assembly.GetManifestResourceStream($"AirFlash.Core.Strings.{resource}.json")!;
            var translations = JsonSerializer.Deserialize<Dictionary<string, string>>(stream)!;
            Assert.Equal(expected[resource], translations[key]);
            try { L.Initialize([language]); Assert.Equal(expected[resource], L.Get(key)); }
            finally { L.Initialize(["en-US"]); }
        }
        Assert.Equal(key, L.Get(key));
    }

    [Fact]
    public void EmbeddedChineseCatalogPreservesFormatArguments()
    {
        using var stream = typeof(L).Assembly.GetManifestResourceStream("AirFlash.Core.Strings.zh.json")!;
        var translations = JsonSerializer.Deserialize<Dictionary<string, string>>(stream)!;
        Assert.Equal("设置…", translations["Settings…"]);
        foreach (var (english, chinese) in translations)
        {
            Assert.False(string.IsNullOrWhiteSpace(chinese));
            Assert.Equal(System.Text.CompositeFormat.Parse(english).MinimumArgumentCount,
                System.Text.CompositeFormat.Parse(chinese).MinimumArgumentCount);
        }
    }

    [Fact]
    public void EmbeddedTraditionalChineseCatalogPreservesFormatArguments()
    {
        using var stream = typeof(L).Assembly.GetManifestResourceStream("AirFlash.Core.Strings.zh-TW.json")!;
        var translations = JsonSerializer.Deserialize<Dictionary<string, string>>(stream)!;
        Assert.Equal("設定…", translations["Settings…"]);
        foreach (var (english, traditional) in translations)
        {
            Assert.False(string.IsNullOrWhiteSpace(traditional));
            Assert.Equal(System.Text.CompositeFormat.Parse(english).MinimumArgumentCount,
                System.Text.CompositeFormat.Parse(traditional).MinimumArgumentCount);
        }
    }

    [Fact]
    public void GermanCatalogMatchesEnglishCatalogAndPreservesFormatArguments()
    {
        using var englishStream = typeof(L).Assembly.GetManifestResourceStream("AirFlash.Core.Strings.zh.json")!;
        using var germanStream = typeof(L).Assembly.GetManifestResourceStream("AirFlash.Core.Strings.de.json")!;
        var baseline = JsonSerializer.Deserialize<Dictionary<string, string>>(englishStream)!;
        var german = JsonSerializer.Deserialize<Dictionary<string, string>>(germanStream)!;
        Assert.Equal(baseline.Keys.Order(), german.Keys.Order());
        Assert.Equal("Einstellungen…", german["Settings…"]);
        foreach (var (key, translated) in german)
        {
            Assert.False(string.IsNullOrWhiteSpace(translated));
            Assert.Equal(System.Text.CompositeFormat.Parse(key).MinimumArgumentCount,
                System.Text.CompositeFormat.Parse(translated).MinimumArgumentCount);
        }
    }

    [Fact]
    public void GermanIsUsedByTheRuntime()
    {
        try
        {
            L.Initialize(["de-DE"]);
            Assert.Equal("Einstellungen…", L.Get("Settings…"));
            Assert.Equal("HomePod · Ziel 2 ms", L.Format("{0} · target {1} ms", "HomePod", 2));
        }
        finally { L.Initialize(["en-US"]); }
    }

    [Fact]
    public void SpanishCatalogMatchesEnglishCatalogAndPreservesFormatArguments()
    {
        using var englishStream = typeof(L).Assembly.GetManifestResourceStream("AirFlash.Core.Strings.zh.json")!;
        using var spanishStream = typeof(L).Assembly.GetManifestResourceStream("AirFlash.Core.Strings.es.json")!;
        var baseline = JsonSerializer.Deserialize<Dictionary<string, string>>(englishStream)!;
        var spanish = JsonSerializer.Deserialize<Dictionary<string, string>>(spanishStream)!;
        Assert.Equal(baseline.Keys.Order(), spanish.Keys.Order());
        Assert.Equal("Configuración…", spanish["Settings…"]);
        foreach (var (key, translated) in spanish)
        {
            Assert.False(string.IsNullOrWhiteSpace(translated));
            Assert.Equal(System.Text.CompositeFormat.Parse(key).MinimumArgumentCount,
                System.Text.CompositeFormat.Parse(translated).MinimumArgumentCount);
        }
    }

    [Fact]
    public void SpanishIsUsedByTheRuntime()
    {
        try
        {
            L.Initialize(["es-ES"]);
            Assert.Equal("Configuración…", L.Get("Settings…"));
            Assert.Equal("HomePod · objetivo 2 ms", L.Format("{0} · target {1} ms", "HomePod", 2));
        }
        finally { L.Initialize(["en-US"]); }
    }

    private static readonly string[] CatalogLanguages = ["zh", "zh-TW", "de", "es", "fr", "it", "ja", "ko", "pt", "ru"];
    private static readonly Regex LocalizedCall = new(@"\bL\.(?:Get|Format)\s*\(");
    private static readonly Regex ConstantIdentifier = new(@"^(?:\w+\.)?(\w+)$");

    public static TheoryData<string> AllCatalogLanguages => new()
    {
        "zh", "zh-TW", "de", "es", "fr", "it", "ja", "ko", "pt", "ru"
    };

    [Theory]
    [MemberData(nameof(AllCatalogLanguages))]
    public void EveryCatalogMatchesChineseCatalogAndPreservesFormatArguments(string language)
    {
        var baseline = LoadCatalog("zh");
        var catalog = LoadCatalog(language);
        Assert.Equal(baseline.Keys.OrderBy(key => key, StringComparer.Ordinal), catalog.Keys.OrderBy(key => key, StringComparer.Ordinal));
        foreach (var (key, translated) in catalog)
        {
            Assert.False(string.IsNullOrWhiteSpace(translated));
            Assert.Equal(System.Text.CompositeFormat.Parse(key).MinimumArgumentCount,
                System.Text.CompositeFormat.Parse(translated).MinimumArgumentCount);
        }
    }

    // Known limitation: indirect local-variable/array key helpers (CoffeeWindow.descriptionKey,
    // MuteRecoveryWindow.AddChoice labels, EqualizerEditor.Names) and XAML-driven
    // TextExtension are not statically resolved; XAML keys are scanned through the
    // {loc:Text} markup extension, and switch-expression result literals such as
    // SoundGlowPanel.PaletteLabel are literal keys and are scanned. A Roslyn analyzer
    // for the remaining indirect call sites is deferred.
    [Fact]
    public void ProductionSourceKeysExistInEveryEmbeddedCatalog()
    {
        var root = FindRepositoryRoot();
        var codeFiles = ProductionSourceFiles(root, ".cs").ToArray();
        var xamlFiles = ProductionSourceFiles(root, ".xaml").ToArray();
        Assert.NotEmpty(codeFiles);
        Assert.NotEmpty(xamlFiles);
        var constants = CollectStringConstants(codeFiles);
        var keys = new HashSet<string>(StringComparer.Ordinal);
        foreach (var file in codeFiles) keys.UnionWith(ExtractCSharpKeys(File.ReadAllText(file), constants));
        foreach (var file in xamlFiles) keys.UnionWith(ExtractXamlKeys(File.ReadAllText(file)));
        Assert.Contains("Name", keys);
        var catalogs = CatalogLanguages.Select(language => (Language: language, Catalog: LoadCatalog(language))).ToArray();
        var missing = new List<string>();
        foreach (var (language, catalog) in catalogs)
        {
            var absent = keys.Where(key => !catalog.ContainsKey(key)).OrderBy(key => key, StringComparer.Ordinal).ToArray();
            if (absent.Length > 0)
                missing.Add(language + ": " + string.Join(", ", absent.Select(key => "\"" + key + "\"")));
        }
        Assert.True(missing.Count == 0, "Production localization keys missing from catalogs:\n" + string.Join("\n", missing));
    }

    [Theory]
    [InlineData("""L.Get("Plain key")""", "Plain key")]
    [InlineData("""L.Format(flag ? "Yes {0}" : "No {0}", value)""", "Yes {0}")]
    [InlineData("""L.Format(flag ? "Yes {0}" : "No {0}", value)""", "No {0}")]
    [InlineData("""L.Get(mode switch { "pattern" => "Result A", _ => "Result B" })""", "Result A")]
    [InlineData("""L.Get(mode switch { "pattern" => "Result A", _ => "Result B" })""", "Result B")]
    public void CSharpKeyExtractorHandlesStringsTernariesAndSwitchExpressions(string code, string expected)
        => Assert.Contains(expected, ExtractCSharpKeys(code, new Dictionary<string, string>(StringComparer.Ordinal)));

    [Fact]
    public void CSharpKeyExtractorSkipsSwitchPatternsAndResolvesStringConstants()
    {
        const string code = """
            var key = L.Get(mode switch { "pattern" => "First", _ => "Second" });
            var constant = L.Get(MixedGroupMessage.ActionKey);
            var local = L.Get(OutdatedReasonKey);
            var escaped = L.Format("Escaped \"quote\"\n", value);
            """;
        var constants = new Dictionary<string, string>(StringComparer.Ordinal)
        {
            ["ActionKey"] = "Constant action",
            ["OutdatedReasonKey"] = "Constant reason {0}"
        };
        var keys = ExtractCSharpKeys(code, constants);
        Assert.DoesNotContain("pattern", keys);
        Assert.Contains("First", keys);
        Assert.Contains("Second", keys);
        Assert.Contains("Constant action", keys);
        Assert.Contains("Constant reason {0}", keys);
        Assert.Contains("Escaped \"quote\"\n", keys);
    }

    [Theory]
    [InlineData("""<TextBlock Text="{loc:Text 'Quoted key'}"/>""", "Quoted key")]
    [InlineData("""<TextBlock Text="{loc:Text UnquotedKey}"/>""", "UnquotedKey")]
    [InlineData("""<TextBlock Text="{loc:Text 'Line one,&#10;line two'}"/>""", "Line one,\nline two")]
    public void XamlKeyExtractorHandlesQuotedUnquotedAndEntityKeys(string xaml, string expected)
        => Assert.Contains(expected, ExtractXamlKeys(xaml));

    [Fact]
    public void XamlKeyExtractorIgnoresBindings()
        => Assert.DoesNotContain("Name", ExtractXamlKeys("""<TextBlock Text="{Binding Name}"/>"""));

    private static Dictionary<string, string> LoadCatalog(string language)
    {
        using var stream = typeof(L).Assembly.GetManifestResourceStream($"AirFlash.Core.Strings.{language}.json")
            ?? throw new InvalidOperationException("Missing embedded catalog for " + language);
        return JsonSerializer.Deserialize<Dictionary<string, string>>(stream)
            ?? throw new InvalidOperationException("Invalid embedded catalog for " + language);
    }

    private static string FindRepositoryRoot()
    {
        for (var directory = new DirectoryInfo(AppContext.BaseDirectory); directory is not null; directory = directory.Parent)
            if (File.Exists(Path.Combine(directory.FullName, "desktop", "AirFlash.sln")))
                return directory.FullName;
        throw new InvalidOperationException("desktop/AirFlash.sln was not found above " + AppContext.BaseDirectory);
    }

    private static IEnumerable<string> ProductionSourceFiles(string root, string extension)
    {
        foreach (var area in new[] { "desktop/AirFlash.Core", "desktop/AirFlash.App" })
        {
            var directory = Path.Combine(root, area.Replace('/', Path.DirectorySeparatorChar));
            if (!Directory.Exists(directory)) continue;
            var files = Directory.EnumerateFiles(directory, "*" + extension, SearchOption.AllDirectories)
                .OrderBy(file => file, StringComparer.Ordinal);
            foreach (var file in files)
            {
                var relative = Path.GetRelativePath(directory, file);
                var segments = relative.Split([Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar], StringSplitOptions.RemoveEmptyEntries);
                if (segments.Any(segment => segment is "Verification" or "bin" or "obj")) continue;
                yield return file;
            }
        }
    }

    private static Dictionary<string, string> CollectStringConstants(IEnumerable<string> codeFiles)
    {
        var constants = new Dictionary<string, string>(StringComparer.Ordinal);
        var declaration = new Regex(@"const\s+string\s+(\w+)\s*=\s*""((?:[^""\\]|\\.)*)""");
        foreach (var file in codeFiles)
            foreach (Match match in declaration.Matches(File.ReadAllText(file)))
                constants[match.Groups[1].Value] = DecodeCSharpString(match.Groups[2].Value);
        return constants;
    }

    private static HashSet<string> ExtractCSharpKeys(string source, IReadOnlyDictionary<string, string> constants)
    {
        var keys = new HashSet<string>(StringComparer.Ordinal);
        foreach (Match match in LocalizedCall.Matches(source))
        {
            if (FirstArgument(source, match.Index + match.Length) is not { } argument) continue;
            if (TryResolveConstant(argument, constants, out var resolved)) { keys.Add(resolved); continue; }
            keys.UnionWith(ExtractStringLiterals(argument));
        }
        return keys;
    }

    private static string? FirstArgument(string source, int start)
    {
        var paren = 1;
        var brace = 0;
        var bracket = 0;
        for (var index = start; index < source.Length;)
        {
            var current = source[index];
            if (current == '/' && index + 1 < source.Length && source[index + 1] == '/')
            {
                while (index < source.Length && source[index] != '\n') index++;
                continue;
            }
            if (current == '/' && index + 1 < source.Length && source[index + 1] == '*')
            {
                index += 2;
                while (index + 1 < source.Length && !(source[index] == '*' && source[index + 1] == '/')) index++;
                index = Math.Min(source.Length, index + 2);
                continue;
            }
            if (current == '@' && index + 1 < source.Length && source[index + 1] == '"')
            {
                index += 2;
                while (index < source.Length)
                {
                    if (source[index] == '"')
                    {
                        if (index + 1 < source.Length && source[index + 1] == '"') { index += 2; continue; }
                        index++;
                        break;
                    }
                    index++;
                }
                continue;
            }
            if (current == '"')
            {
                index++;
                while (index < source.Length)
                {
                    if (source[index] == '\\') { index += 2; continue; }
                    if (source[index] == '"') { index++; break; }
                    index++;
                }
                continue;
            }
            if (current == '\'')
            {
                index++;
                while (index < source.Length)
                {
                    if (source[index] == '\\') { index += 2; continue; }
                    if (source[index] == '\'') { index++; break; }
                    index++;
                }
                continue;
            }
            switch (current)
            {
                case '(': paren++; index++; break;
                case ')':
                    paren--;
                    if (paren == 0) return source[start..index];
                    index++;
                    break;
                case '{': brace++; index++; break;
                case '}': if (brace > 0) brace--; index++; break;
                case '[': bracket++; index++; break;
                case ']': if (bracket > 0) bracket--; index++; break;
                case ',' when paren == 1 && brace == 0 && bracket == 0: return source[start..index];
                default: index++; break;
            }
        }
        return null;
    }

    private static bool TryResolveConstant(string argument, IReadOnlyDictionary<string, string> constants, out string value)
    {
        value = "";
        var trimmed = argument.Trim();
        if (trimmed.StartsWith('(') && trimmed.EndsWith(')')) trimmed = trimmed[1..^1].Trim();
        var match = ConstantIdentifier.Match(trimmed);
        if (!match.Success || !constants.TryGetValue(match.Groups[1].Value, out var resolved)) return false;
        value = resolved;
        return true;
    }

    private static HashSet<string> ExtractStringLiterals(string argument)
    {
        var keys = new HashSet<string>(StringComparer.Ordinal);
        for (var index = 0; index < argument.Length;)
        {
            var current = argument[index];
            if (current == '"' && (index == 0 || argument[index - 1] != '@'))
            {
                var start = index + 1;
                var cursor = start;
                var escaped = false;
                while (cursor < argument.Length)
                {
                    if (escaped) { escaped = false; cursor++; continue; }
                    if (argument[cursor] == '\\') { escaped = true; cursor++; continue; }
                    if (argument[cursor] == '"') break;
                    cursor++;
                }
                var raw = argument[start..Math.Min(cursor, argument.Length)];
                if (!FollowedByArrow(argument, cursor)) keys.Add(DecodeCSharpString(raw));
                index = Math.Min(cursor + 1, argument.Length);
                continue;
            }
            if (current == '@' && index + 1 < argument.Length && argument[index + 1] == '"')
            {
                var start = index + 2;
                var cursor = start;
                while (cursor < argument.Length)
                {
                    if (argument[cursor] == '"')
                    {
                        if (cursor + 1 < argument.Length && argument[cursor + 1] == '"') { cursor += 2; continue; }
                        break;
                    }
                    cursor++;
                }
                var raw = argument[start..Math.Min(cursor, argument.Length)].Replace("\"\"", "\"");
                if (!FollowedByArrow(argument, cursor)) keys.Add(raw);
                index = Math.Min(cursor + 1, argument.Length);
                continue;
            }
            if (current == '\'')
            {
                index++;
                while (index < argument.Length)
                {
                    if (argument[index] == '\\') { index += 2; continue; }
                    if (argument[index] == '\'') { index++; break; }
                    index++;
                }
                continue;
            }
            index++;
        }
        return keys;
    }

    private static bool FollowedByArrow(string text, int closingQuoteIndex)
    {
        var index = closingQuoteIndex + 1;
        while (index < text.Length && char.IsWhiteSpace(text[index])) index++;
        return index + 1 < text.Length && text[index] == '=' && text[index + 1] == '>';
    }

    private static string DecodeCSharpString(string value)
    {
        if (!value.Contains('\\')) return value;
        var builder = new StringBuilder(value.Length);
        for (var index = 0; index < value.Length; index++)
        {
            var current = value[index];
            if (current != '\\') { builder.Append(current); continue; }
            if (++index >= value.Length) break;
            var escaped = value[index];
            switch (escaped)
            {
                case 'n': builder.Append('\n'); break;
                case 'r': builder.Append('\r'); break;
                case 't': builder.Append('\t'); break;
                case '\\': builder.Append('\\'); break;
                case '"': builder.Append('"'); break;
                case '\'': builder.Append('\''); break;
                case '0': builder.Append('\0'); break;
                case 'u' when index + 4 < value.Length
                    && ushort.TryParse(value.AsSpan(index + 1, 4), NumberStyles.HexNumber, CultureInfo.InvariantCulture, out var unicode):
                    builder.Append((char)unicode);
                    index += 4;
                    break;
                case 'x':
                    var start = index + 1;
                    var end = start;
                    while (end < value.Length && end < start + 4 && char.IsAsciiHexDigit(value[end])) end++;
                    if (end > start && int.TryParse(value.AsSpan(start, end - start), NumberStyles.HexNumber, CultureInfo.InvariantCulture, out var code))
                    {
                        builder.Append((char)code);
                        index = end - 1;
                    }
                    else builder.Append('x');
                    break;
                default: builder.Append(escaped); break;
            }
        }
        return builder.ToString();
    }

    private static HashSet<string> ExtractXamlKeys(string xaml)
    {
        var keys = new HashSet<string>(StringComparer.Ordinal);
        var marker = "{loc:Text";
        var index = 0;
        while ((index = xaml.IndexOf(marker, index, StringComparison.Ordinal)) >= 0)
        {
            var cursor = index + marker.Length;
            if (cursor < xaml.Length && xaml[cursor] is not ('}' or ' ' or '\t' or '\r' or '\n'))
            {
                index = cursor;
                continue;
            }
            while (cursor < xaml.Length && char.IsWhiteSpace(xaml[cursor])) cursor++;
            string key;
            if (cursor < xaml.Length && (xaml[cursor] == '\'' || xaml[cursor] == '"'))
            {
                var quote = xaml[cursor++];
                var start = cursor;
                while (cursor < xaml.Length && xaml[cursor] != quote) cursor++;
                key = xaml[start..cursor];
                if (cursor < xaml.Length) cursor++;
            }
            else
            {
                var start = cursor;
                while (cursor < xaml.Length && xaml[cursor] is not ('}' or ',' or ' ' or '\t' or '\r' or '\n')) cursor++;
                key = xaml[start..cursor];
            }
            key = WebUtility.HtmlDecode(key);
            if (key.Length > 0) keys.Add(key);
            index = cursor;
        }
        return keys;
    }
}
