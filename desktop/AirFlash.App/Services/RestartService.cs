using System.Diagnostics;
using System.Globalization;
using AirFlash.Core;
namespace AirFlash.App.Services;

public interface IRestartService
{
    void Schedule();
}
public sealed class RestartService : IRestartService
{
    public void Schedule()
    {
        var launch = ProcessCommandLine.Build(Environment.ProcessPath, AppContext.BaseDirectory,
            typeof(RestartService).Assembly.GetName().Name!,
            ["--restart-after",
             Environment.ProcessId.ToString(CultureInfo.InvariantCulture),
             Process.GetCurrentProcess().StartTime.ToUniversalTime().Ticks.ToString(CultureInfo.InvariantCulture)]);
        var start = new ProcessStartInfo(launch.Executable) { UseShellExecute = false, CreateNoWindow = true, WorkingDirectory = AppContext.BaseDirectory };
        foreach (var argument in launch.Arguments) start.ArgumentList.Add(argument);
        using var process = Process.Start(start) ?? throw new IOException("Could not restart AirFlash.");
    }
    internal static void WaitForPreviousProcess(string[] args)
    {
        if (args.Length == 0 || args[0] != "--restart-after") return;
        if (args.Length != 3 || !int.TryParse(args[1], out var id) || !long.TryParse(args[2], out var startedAt) || id == Environment.ProcessId)
            throw new ArgumentException("Invalid restart arguments.");
        Process previous;
        try { previous = Process.GetProcessById(id); }
        catch (ArgumentException) { return; }
        using (previous)
        {
            if (previous.StartTime.ToUniversalTime().Ticks != startedAt) return;
            if (!previous.WaitForExit(30000)) throw new TimeoutException("AirFlash could not restart because the previous process is still running.");
        }
    }
}
