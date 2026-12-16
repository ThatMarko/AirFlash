using System.Diagnostics;

namespace AirFlash.Tests;

internal static class FakeEngineProcess
{
    internal static ProcessStartInfo StartInfo(string mode)
    {
        var start = new ProcessStartInfo(HostPath())
        {
            UseShellExecute = false,
            RedirectStandardInput = true,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            CreateNoWindow = true,
        };
        start.ArgumentList.Add(Path.Combine(AppContext.BaseDirectory, "AirFlash.FakeEngine.dll"));
        start.ArgumentList.Add(mode);
        return start;
    }

    private static string HostPath()
    {
        var configured = Environment.GetEnvironmentVariable("DOTNET_HOST_PATH");
        if (!string.IsNullOrWhiteSpace(configured)) return configured;
        var processPath = Environment.ProcessPath;
        return processPath is { Length: > 0 }
            && string.Equals(Path.GetFileNameWithoutExtension(processPath), "dotnet", StringComparison.OrdinalIgnoreCase)
            ? processPath
            : "dotnet";
    }
}
