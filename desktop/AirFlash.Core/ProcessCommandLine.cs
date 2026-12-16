using System.Text;

namespace AirFlash.Core;

internal static class ProcessCommandLine
{
    internal static (string Executable, IReadOnlyList<string> Arguments) Build(
        string? processPath, string baseDirectory, string entryAssemblyName,
        IReadOnlyList<string> arguments, Func<string, bool>? fileExists = null)
    {
        if (string.IsNullOrWhiteSpace(processPath))
            throw new IOException("Cannot locate the application executable.");
        if (Path.GetFileNameWithoutExtension(processPath).Equals("dotnet", StringComparison.OrdinalIgnoreCase))
        {
            if (string.IsNullOrWhiteSpace(entryAssemblyName))
                throw new IOException("Cannot locate the managed application entry point.");
            var assembly = Path.Combine(baseDirectory, entryAssemblyName + ".dll");
            if (!(fileExists ?? File.Exists)(assembly))
                throw new IOException("Cannot locate the managed application entry point.");
            return (processPath, [assembly, .. arguments]);
        }
        return (processPath, [.. arguments]);
    }

    internal static string Format(string executable, IReadOnlyList<string> arguments)
    {
        var builder = new StringBuilder(Quote(executable));
        foreach (var argument in arguments)
        {
            builder.Append(' ');
            if (RequiresQuotes(argument)) builder.Append(Quote(argument));
            else builder.Append(argument);
        }
        return builder.ToString();
    }

    private static bool RequiresQuotes(string argument) =>
        argument.Length == 0 || argument.Any(char.IsWhiteSpace) || argument.Contains('"')
        || argument.Contains('\\') || argument.Contains('/');

    private static string Quote(string value)
    {
        var builder = new StringBuilder(value.Length + 2);
        builder.Append('"');
        var backslashes = 0;
        foreach (var ch in value)
        {
            if (ch == '\\') { backslashes++; continue; }
            if (ch == '"')
            {
                builder.Append('\\', backslashes * 2 + 1);
                builder.Append('"');
                backslashes = 0;
                continue;
            }
            if (backslashes > 0) { builder.Append('\\', backslashes); backslashes = 0; }
            builder.Append(ch);
        }
        builder.Append('\\', backslashes * 2);
        builder.Append('"');
        return builder.ToString();
    }
}
