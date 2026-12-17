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
            AssertFormatPlaceholders(english, chinese);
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
            AssertFormatPlaceholders(english, traditional);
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
            AssertFormatPlaceholders(key, translated);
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
            AssertFormatPlaceholders(key, translated);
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

    [Fact]
    public void TypeRangesIgnoreBracelessPositionalRecordBeforeNextType()
    {
        const string source = "public sealed record A(int X);\npublic static class B { public const string K = \"k\"; }";
        var masked = MaskCommentsAndStrings(source);
        var types = TypeRanges(masked);
        var range = Assert.Single(types);
        Assert.Equal("B", range.Name);
        Assert.Equal("B", TypeAt(types, masked.IndexOf("const", StringComparison.Ordinal)));
    }

    private static readonly string[] CatalogLanguages = ["zh", "zh-TW", "de", "es", "fr", "it", "ja", "ko", "pt", "ru"];
    private static readonly string[] DynamicLocalizationKeys = [
        "WeChat and Alipay payment QR codes", "PayPal payment QR code",
        "Restore saved mute setting", "Keep current mute setting",
        "Flat", "Bass boost", "Vocals", "Pop", "Rock"
    ];
    private static readonly (string File, string Argument)[] DynamicLocalizationSites = [
        ("desktop/AirFlash.App/Ui/CoffeeWindow.cs", "descriptionKey"),
        ("desktop/AirFlash.App/Ui/MuteRecoveryWindow.cs", "label"),
        ("desktop/AirFlash.App/Ui/TextExtension.cs", "english"),
        ("desktop/AirFlash.App/ViewModels/EqualizerEditor.cs", "name")
    ];
    private static readonly Regex LocalizedCall = new(@"\bL\.(?:Get|Format)\s*\(");
    private static readonly Regex ConstantIdentifier = new(@"^(?:(?<qualifier>\w+)\.)?(?<name>\w+)$");
    private static readonly Regex TypeDeclaration = new(@"\b(?:class|struct|interface|record(?:\s+(?:class|struct))?)\s+([A-Za-z_]\w*)");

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
            AssertFormatPlaceholders(key, translated);
        }
    }

    [Fact]
    public void FormatArgumentIndexesCaptureExactPlaceholderCounts()
    {
        Assert.Equal(new[] { 0, 1, 1 }, FormatArgumentIndexes("{0} {1} {1}"));
        Assert.Equal(new[] { 0 }, FormatArgumentIndexes("literal {{0}} {0}"));
        Assert.Equal(new[] { 1, 2 }, FormatArgumentIndexes("{2} format {1:N2}"));
        Assert.NotEqual(FormatArgumentIndexes("{0} {0}"), FormatArgumentIndexes("{0}"));
    }

    [Fact]
    public void ProductionSourceKeysExistInEveryEmbeddedCatalog()
    {
        var root = FindRepositoryRoot();
        var codeFiles = ProductionSourceFiles(root, ".cs").ToArray();
        var xamlFiles = ProductionSourceFiles(root, ".xaml").ToArray();
        Assert.NotEmpty(codeFiles);
        Assert.NotEmpty(xamlFiles);
        var constants = CollectStringConstants(codeFiles);
        var unresolved = new List<UnresolvedLocalizationCall>();
        var keys = new HashSet<string>(DynamicLocalizationKeys, StringComparer.Ordinal);
        foreach (var file in codeFiles)
            keys.UnionWith(ExtractCSharpKeys(File.ReadAllText(file), constants, Path.GetRelativePath(root, file).Replace('\\', '/'), unresolved));
        foreach (var file in xamlFiles) keys.UnionWith(ExtractXamlKeys(File.ReadAllText(file)));
        Assert.Contains("Name", keys);
        var unexpected = unresolved.Where(call => !DynamicLocalizationSites.Contains((call.File, call.Argument))).ToArray();
        Assert.True(unexpected.Length == 0, "Unresolved production localization calls:\n"
            + string.Join("\n", unexpected.Select(call => $"{call.File}:{call.Line}: {call.Argument}")));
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

    [Fact]
    public void CSharpKeyExtractorIgnoresCommentsAndQuotedCallText()
    {
        const string code = """
            // L.Get("Commented key")
            /* L.Get("Block key") */
            var text = "L.Get(\"Quoted key\")";
            var actual = L.Get("Real key");
            var interpolated = $"{L.Get("Interpolated key")}";
            """;
        var keys = ExtractCSharpKeys(code, new Dictionary<string, string>(StringComparer.Ordinal));
        Assert.Equal(new[] { "Interpolated key", "Real key" }, keys.OrderBy(key => key, StringComparer.Ordinal));
    }

    [Fact]
    public void CSharpKeyExtractorReportsUnresolvedIdentifierArguments()
    {
        var keys = ExtractCSharpKeys("""var key = L.Get(missingKey);""", new Dictionary<string, string>(StringComparer.Ordinal), out var unresolved);
        Assert.Empty(keys);
        var call = Assert.Single(unresolved);
        Assert.Equal("missingKey", call.Argument);
        Assert.Equal(1, call.Line);
    }

    [Fact]
    public void CSharpKeyExtractorFindsLocalizedCallsInInterpolatedRawStrings()
    {
        const string code = "var text = $\"\"\"prefix {L.Get(\"RawStringKey\")} suffix\"\"\";\n" +
            "var json = $$\"\"\"{ value: {{L.Format(\"RawFormatKey\", 1)}} }\"\"\";";
        var keys = ExtractCSharpKeys(code, new Dictionary<string, string>(StringComparer.Ordinal));
        Assert.Contains("RawStringKey", keys);
        Assert.Contains("RawFormatKey", keys);
    }

    [Fact]
    public void CSharpKeyExtractorScopesConstantsByType()
    {
        var scope = new ConstantScope();
        scope.Qualified["First.Key"] = "First key";
        scope.Qualified["Second.Key"] = "Second key";
        const string code = """
            class First { string Get() => L.Get(Key); }
            class Second { string Get() => L.Get(Key); string Other() => L.Get(First.Key); }
            """;
        var keys = ExtractCSharpKeys(code, scope, "fixture", []);
        Assert.Equal(new[] { "First key", "Second key" }, keys.OrderBy(key => key, StringComparer.Ordinal));
    }

    [Fact]
    public void ConstantEvaluatorSupportsVerbatimAndConcatenatedStrings()
    {
        Assert.True(TryEvaluateStringConstant("\"Part\" + \" two\"", out var concatenated));
        Assert.Equal("Part two", concatenated);
        Assert.True(TryEvaluateStringConstant("@\"Verbatim \"\"key\"\"\"", out var verbatim));
        Assert.Equal("Verbatim \"key\"", verbatim);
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

    private sealed record UnresolvedLocalizationCall(string File, int Line, string Argument);
    private sealed record TypeRange(string Name, int Start, int End);

    private sealed class ConstantScope
    {
        public Dictionary<string, string> Qualified { get; } = new(StringComparer.Ordinal);
        public Dictionary<string, string> Simple { get; } = new(StringComparer.Ordinal);
        public bool LegacySimple { get; init; }
        public bool TryResolve(string argument, string? currentType, out string value)
        {
            value = "";
            var trimmed = argument.Trim();
            if (trimmed.Length >= 2 && trimmed[0] == '(' && trimmed[^1] == ')') trimmed = trimmed[1..^1].Trim();
            var match = ConstantIdentifier.Match(trimmed);
            if (!match.Success) return false;
            var name = match.Groups["name"].Value;
            var qualifier = match.Groups["qualifier"].Value;
            if (LegacySimple)
            {
                if (!Simple.TryGetValue(name, out var simple)) return false;
                value = simple;
                return true;
            }
            var key = qualifier.Length > 0 ? qualifier + "." + name : currentType is null ? "" : currentType + "." + name;
            if (key.Length == 0 || !Qualified.TryGetValue(key, out var resolved)) return false;
            value = resolved;
            return true;
        }
    }

    private static ConstantScope CollectStringConstants(IEnumerable<string> codeFiles)
    {
        var constants = new ConstantScope();
        var declaration = new Regex(@"\bconst\s+string\s+(\w+)\s*=([^;]*);");
        foreach (var file in codeFiles)
        {
            var source = File.ReadAllText(file);
            var masked = MaskCommentsAndStrings(source);
            var types = TypeRanges(masked);
            foreach (Match match in declaration.Matches(masked))
            {
                var expression = source.Substring(match.Groups[2].Index, match.Groups[2].Length);
                if (!TryEvaluateStringConstant(expression, out var value)) continue;
                if (TypeAt(types, match.Index) is not { } owner) continue;
                constants.Qualified[owner + "." + match.Groups[1].Value] = value;
            }
        }
        return constants;
    }

    private static HashSet<string> ExtractCSharpKeys(string source, IReadOnlyDictionary<string, string> constants)
        => ExtractCSharpKeys(source, constants, out _);

    private static HashSet<string> ExtractCSharpKeys(string source, IReadOnlyDictionary<string, string> constants, out List<UnresolvedLocalizationCall> unresolved)
    {
        var scope = new ConstantScope { LegacySimple = true };
        foreach (var (name, value) in constants) scope.Simple[name] = value;
        unresolved = [];
        return ExtractCSharpKeys(source, scope, "<source>", unresolved);
    }

    private static HashSet<string> ExtractCSharpKeys(string source, ConstantScope constants, string file, List<UnresolvedLocalizationCall> unresolved)
    {
        var keys = new HashSet<string>(StringComparer.Ordinal);
        var masked = MaskCommentsAndStrings(source);
        var types = TypeRanges(masked);
        foreach (Match match in LocalizedCall.Matches(masked))
        {
            if (FirstArgument(source, match.Index + match.Length) is not { } argument) continue;
            if (constants.TryResolve(argument, TypeAt(types, match.Index), out var resolved)) { keys.Add(resolved); continue; }
            var literals = ExtractStringLiterals(argument);
            if (literals.Count > 0) { keys.UnionWith(literals); continue; }
            unresolved.Add(new UnresolvedLocalizationCall(file, LineNumber(source, match.Index), argument.Trim()));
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

    private static int LineNumber(string source, int index)
    {
        var line = 1;
        for (var cursor = 0; cursor < index && cursor < source.Length; cursor++) if (source[cursor] == '\n') line++;
        return line;
    }

    private static string? TypeAt(List<TypeRange> types, int index)
        => types.Where(range => index > range.Start && index < range.End).OrderByDescending(range => range.Start).FirstOrDefault()?.Name;

    private static List<TypeRange> TypeRanges(string masked)
    {
        var types = new List<TypeRange>();
        foreach (Match match in TypeDeclaration.Matches(masked))
        {
            var name = match.Groups[1].Value;
            if (name is "where" or "new" or "class" or "struct" or "interface" or "record") continue;
            var delimiter = masked.IndexOfAny(new[] { '{', ';' }, match.Index + match.Length);
            if (delimiter < 0 || masked[delimiter] != '{') continue;
            var open = delimiter;
            var depth = 1;
            var close = open + 1;
            while (close < masked.Length && depth > 0)
            {
                if (masked[close] == '{') depth++;
                else if (masked[close] == '}') depth--;
                close++;
            }
            if (depth != 0) continue;
            types.Add(new TypeRange(name, open, close - 1));
        }
        return types;
    }

    private static bool TryEvaluateStringConstant(string expression, out string value)
    {
        value = "";
        var builder = new StringBuilder();
        var index = 0;
        var any = false;
        while (index < expression.Length)
        {
            var current = expression[index];
            if (char.IsWhiteSpace(current) || current is '+' or '(' or ')') { index++; continue; }
            if (current == '"')
            {
                var start = ++index;
                var escaped = false;
                while (index < expression.Length)
                {
                    if (escaped) { escaped = false; index++; continue; }
                    if (expression[index] == '\\') { escaped = true; index++; continue; }
                    if (expression[index] == '"') break;
                    index++;
                }
                if (index >= expression.Length) return false;
                builder.Append(DecodeCSharpString(expression[start..index]));
                any = true;
                index++;
                continue;
            }
            if (current == '@' && index + 1 < expression.Length && expression[index + 1] == '"')
            {
                var start = index + 2;
                index = start;
                while (index < expression.Length)
                {
                    if (expression[index] == '"')
                    {
                        if (index + 1 < expression.Length && expression[index + 1] == '"') { index += 2; continue; }
                        break;
                    }
                    index++;
                }
                if (index >= expression.Length) return false;
                builder.Append(expression[start..index].Replace("\"\"", "\""));
                any = true;
                index++;
                continue;
            }
            return false;
        }
        if (!any) return false;
        value = builder.ToString();
        return true;
    }

    private static string MaskCommentsAndStrings(string source)
    {
        var output = new char[source.Length];
        Array.Fill(output, ' ');
        MaskCode(source, 0, source.Length, output, false);
        return new string(output);
    }

    private static int MaskCode(string source, int index, int end, char[] output, bool stopAtUnmatchedBrace)
    {
        var depth = 0;
        while (index < end)
        {
            var current = source[index];
            if (current == '/' && index + 1 < end && source[index + 1] == '/')
            {
                index += 2;
                while (index < end && source[index] != '\n') index++;
                continue;
            }
            if (current == '/' && index + 1 < end && source[index + 1] == '*')
            {
                index += 2;
                while (index + 1 < end && !(source[index] == '*' && source[index + 1] == '/')) index++;
                index = Math.Min(end, index + 2);
                continue;
            }
            if (current == '\'')
            {
                index++;
                while (index < end)
                {
                    if (source[index] == '\\') { index += 2; continue; }
                    if (source[index] == '\'') { index++; break; }
                    index++;
                }
                continue;
            }
            if (TryStringStart(source, index, end, out var quoteIndex, out var interpolated, out var verbatim))
            {
                index = MaskString(source, quoteIndex, end, output, interpolated, verbatim);
                continue;
            }
            if (stopAtUnmatchedBrace)
            {
                if (current == '{') { output[index] = current; depth++; index++; continue; }
                if (current == '}')
                {
                    if (depth == 0) return index + 1;
                    output[index] = current; depth--; index++; continue;
                }
            }
            output[index] = current;
            index++;
        }
        return index;
    }

    private static bool TryStringStart(string source, int index, int end, out int quoteIndex, out bool interpolated, out bool verbatim)
    {
        quoteIndex = index; interpolated = false; verbatim = false;
        if (source[index] == '"') return true;
        if (source[index] is not ('$' or '@')) return false;
        var cursor = index;
        var dollars = 0;
        while (cursor < end && source[cursor] is '$' or '@')
        {
            if (source[cursor] == '$') dollars++;
            else verbatim = true;
            cursor++;
        }
        if (cursor >= end || source[cursor] != '"') return false;
        quoteIndex = cursor;
        interpolated = dollars > 0;
        return true;
    }

    private static int MaskString(string source, int quoteIndex, int end, char[] output, bool interpolated, bool verbatim)
    {
        var quoteRun = 0;
        while (quoteIndex + quoteRun < end && source[quoteIndex + quoteRun] == '"') quoteRun++;
        if (quoteRun >= 3)
        {
            var dollars = 0;
            for (var back = quoteIndex - 1; back >= 0 && source[back] is '$' or '@'; back--)
                if (source[back] == '$') dollars++;
            var cursor = quoteIndex + quoteRun;
            while (cursor < end)
            {
                if (dollars > 0 && source[cursor] == '{')
                {
                    var braces = 1;
                    while (cursor + braces < end && source[cursor + braces] == '{') braces++;
                    if (braces >= dollars)
                    {
                        cursor = MaskCode(source, cursor + dollars, end, output, true);
                        for (var skip = 1; skip < dollars && cursor < end && source[cursor] == '}'; skip++) cursor++;
                        continue;
                    }
                }
                if (source[cursor] != '"') { cursor++; continue; }
                var run = 0;
                while (cursor + run < end && source[cursor + run] == '"') run++;
                cursor += run;
                if (run >= quoteRun) return cursor;
            }
            return end;
        }
        var index = quoteIndex + 1;
        while (index < end)
        {
            var current = source[index];
            if (!verbatim && current == '\\') { index = Math.Min(end, index + 2); continue; }
            if (verbatim && current == '"' && index + 1 < end && source[index + 1] == '"') { index += 2; continue; }
            if (current == '"') return index + 1;
            if (interpolated && current == '{')
            {
                if (index + 1 < end && source[index + 1] == '{') { index += 2; continue; }
                index = MaskCode(source, index + 1, end, output, true);
                continue;
            }
            if (interpolated && current == '}' && index + 1 < end && source[index + 1] == '}') { index += 2; continue; }
            index++;
        }
        return end;
    }

    private static void AssertFormatPlaceholders(string key, string translated)
    {
        _ = CompositeFormat.Parse(key);
        _ = CompositeFormat.Parse(translated);
        Assert.Equal(FormatArgumentIndexes(key), FormatArgumentIndexes(translated));
    }

    private static int[] FormatArgumentIndexes(string format)
    {
        var indexes = new List<int>();
        for (var index = 0; index < format.Length; index++)
        {
            if (format[index] == '{')
            {
                if (index + 1 < format.Length && format[index + 1] == '{') { index++; continue; }
                var start = index + 1;
                var end = start;
                while (end < format.Length && char.IsAsciiDigit(format[end])) end++;
                indexes.Add(int.Parse(format.AsSpan(start, end - start), CultureInfo.InvariantCulture));
                while (end < format.Length && format[end] != '}') end++;
                index = end;
            }
            else if (format[index] == '}' && index + 1 < format.Length && format[index + 1] == '}') index++;
        }
        indexes.Sort();
        return indexes.ToArray();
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
