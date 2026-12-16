using System.Globalization;
using System.Text;
using System.Text.Json;

namespace AirFlash.FakeEngine;

internal static class Program
{
    private const string HelloEvent = "{\"event\":\"hello\"}";
    private const int DrainCharacters = 131072;

    private static async Task<int> Main(string[] args)
    {
        if (args.Length != 1)
        {
            Console.Error.WriteLine("usage: AirFlash.FakeEngine <echo|drain|unresponsive|exit:<code>>");
            return 2;
        }
        var mode = args[0];
        var exitCode = 0;
        if (mode.StartsWith("exit:", StringComparison.Ordinal))
        {
            if (!int.TryParse(mode.AsSpan("exit:".Length), NumberStyles.Integer, CultureInfo.InvariantCulture, out exitCode))
            {
                Console.Error.WriteLine("invalid exit code: " + mode);
                return 2;
            }
        }
        else if (mode is not ("echo" or "drain" or "unresponsive"))
        {
            Console.Error.WriteLine("unknown mode: " + mode);
            return 2;
        }

        using var input = new StreamReader(Console.OpenStandardInput(), new UTF8Encoding(false), detectEncodingFromByteOrderMarks: false, bufferSize: 4096, leaveOpen: true);
        using var output = new StreamWriter(Console.OpenStandardOutput(), new UTF8Encoding(false), bufferSize: 4096, leaveOpen: true)
        {
            AutoFlush = true,
            NewLine = "\n",
        };

        if (mode == "echo")
        {
            while (true)
            {
                var line = await input.ReadLineAsync().ConfigureAwait(false);
                if (line is null) break;
                await WriteLineAsync(output, line).ConfigureAwait(false);
                if (IsStop(line)) break;
            }
            return 0;
        }

        await input.ReadLineAsync().ConfigureAwait(false);
        await WriteLineAsync(output, HelloEvent).ConfigureAwait(false);
        await input.ReadLineAsync().ConfigureAwait(false);
        if (mode.StartsWith("exit:", StringComparison.Ordinal)) return exitCode;
        if (mode == "unresponsive")
        {
            await Task.Delay(Timeout.InfiniteTimeSpan).ConfigureAwait(false);
            return 0;
        }
        await output.WriteAsync(new string('x', DrainCharacters)).ConfigureAwait(false);
        await output.FlushAsync().ConfigureAwait(false);
        return 0;
    }

    private static async Task WriteLineAsync(StreamWriter output, string line)
    {
        await output.WriteLineAsync(line).ConfigureAwait(false);
        await output.FlushAsync().ConfigureAwait(false);
    }

    private static bool IsStop(string line)
    {
        try
        {
            using var document = JsonDocument.Parse(line);
            return document.RootElement.ValueKind == JsonValueKind.Object
                && document.RootElement.TryGetProperty("command", out var command)
                && command.ValueKind == JsonValueKind.String
                && command.GetString() == "stop";
        }
        catch (JsonException)
        {
            return false;
        }
    }
}
