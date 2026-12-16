using AirFlash.Core;
using Microsoft.Win32;
namespace AirFlash.App.Services;

public interface IAutostart
{
    void Set(bool enabled);
    Task SetAsync(bool enabled) => Task.Run(() => Set(enabled));
}
public sealed class Autostart : IAutostart
{
    public void Set(bool enabled)
    {
        string? command = null;
        if (enabled)
        {
            var launch = ProcessCommandLine.Build(Environment.ProcessPath, AppContext.BaseDirectory,
                typeof(Autostart).Assembly.GetName().Name!, ["--startup"]);
            command = ProcessCommandLine.Format(launch.Executable, launch.Arguments);
        }
        using var key = Registry.CurrentUser.CreateSubKey(@"Software\Microsoft\Windows\CurrentVersion\Run", true);
        if (command is not null) key.SetValue(AppPaths.Name, command, RegistryValueKind.String);
        else key.DeleteValue(AppPaths.Name, false);
    }
}
