using AirFlash.Core;
using Xunit;
namespace AirFlash.Tests;

public sealed class ProcessCommandLineTests
{
    [Fact]
    public void Self_contained_command_quotes_path_with_spaces_and_keeps_startup_flag()
    {
        var executable = Path.Combine("Applications Folder", "AirFlash", "AirFlash.exe");
        var launch = ProcessCommandLine.Build(executable, "unused", "AirFlash", ["--startup"]);
        Assert.Equal(executable, launch.Executable);
        Assert.Equal(["--startup"], launch.Arguments);
        Assert.Equal($"\"{executable}\" --startup", ProcessCommandLine.Format(launch.Executable, launch.Arguments));
    }

    [Theory]
    [InlineData("dotnet")]
    [InlineData("dotnet.exe")]
    [InlineData("DOTNET.EXE")]
    public void Dotnet_host_prepends_quoted_managed_entry_assembly(string hostName)
    {
        var host = Path.Combine("Shared Tools", "dotnet", hostName);
        var baseDirectory = Path.Combine("Applications Folder", "AirFlash");
        var assembly = Path.Combine(baseDirectory, "AirFlash.dll");
        var launch = ProcessCommandLine.Build(host, baseDirectory, "AirFlash", ["--startup"], path => path == assembly);
        Assert.Equal(host, launch.Executable);
        Assert.Equal([assembly, "--startup"], launch.Arguments);
        Assert.Equal($"\"{host}\" \"{assembly}\" --startup", ProcessCommandLine.Format(launch.Executable, launch.Arguments));
    }

    [Fact]
    public void Dotnet_host_requires_managed_entry_assembly()
    {
        var host = Path.Combine("tools", "dotnet");
        var error = Assert.Throws<IOException>(() => ProcessCommandLine.Build(host, Path.Combine("missing", "base"), "AirFlash", ["--startup"], _ => false));
        Assert.Equal("Cannot locate the managed application entry point.", error.Message);
    }

    [Theory]
    [InlineData(null)]
    [InlineData("")]
    [InlineData("  ")]
    public void Missing_process_path_fails_clearly(string? processPath)
    {
        var error = Assert.Throws<IOException>(() => ProcessCommandLine.Build(processPath, Path.Combine("base", "folder"), "AirFlash", ["--startup"]));
        Assert.Equal("Cannot locate the application executable.", error.Message);
    }

    [Fact]
    public void Startup_argument_is_emitted_exactly_once_for_direct_and_dotnet_host_launches()
    {
        var executable = Path.Combine("Applications Folder", "AirFlash.exe");
        var direct = ProcessCommandLine.Format(executable,
            ProcessCommandLine.Build(executable, "unused", "AirFlash", ["--startup"]).Arguments);
        Assert.Equal(1, Occurrences(direct, "--startup"));
        var host = Path.Combine("Shared Tools", "dotnet", "dotnet.exe");
        var baseDirectory = Path.Combine("Applications Folder");
        var assembly = Path.Combine(baseDirectory, "AirFlash.dll");
        var hosted = ProcessCommandLine.Format(host,
            ProcessCommandLine.Build(host, baseDirectory, "AirFlash", ["--startup"], path => path == assembly).Arguments);
        Assert.Equal(1, Occurrences(hosted, "--startup"));
    }

    private static int Occurrences(string value, string token) => value.Split(token).Length - 1;
}
