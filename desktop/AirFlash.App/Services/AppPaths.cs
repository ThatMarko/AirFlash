using AirFlash.Core;
using System.Diagnostics;
using System.Reflection;
using System.Security.Cryptography;
namespace AirFlash.App.Services;

public static class AppPaths
{
    public const string Name = "AirFlash";
    private static Version AssemblyVersion => typeof(AppPaths).Assembly.GetName().Version!;
    private static string? InformationalVersion => typeof(AppPaths).Assembly.GetCustomAttribute<AssemblyInformationalVersionAttribute>()?.InformationalVersion;
    public static string Version => AssemblyVersion.ToString(3);
    public static string DisplayVersion => AppVersion.Normalize(InformationalVersion, AssemblyVersion);
    public static string VersionLabel => AppVersion.Label(InformationalVersion, AssemblyVersion);
    public static bool IsPreview => AppVersion.IsPreview(InformationalVersion, AssemblyVersion);
    public static bool IsDevelopment => AppVersion.IsDevelopment(InformationalVersion, AssemblyVersion);
    public static string DataDirectory { get; set; } = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData), Name);
    public static string LogDirectory => Path.Combine(DataDirectory, "logs");
    private static readonly Dictionary<string, long> ProcessLogOffsets = new(StringComparer.OrdinalIgnoreCase);
    public static void Log(string message)
    {
        try
        {
            lock (LogLock)
            {
                Directory.CreateDirectory(LogDirectory);
                var path = Path.Combine(LogDirectory, $"wpf-{DateTime.Today:yyyy-MM-dd}.log");
                if (!ProcessLogOffsets.ContainsKey(path))
                {
                    var offset = 0L;
                    if (File.Exists(path))
                        using (var existing = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete)) offset = existing.Length;
                    ProcessLogOffsets[path] = offset;
                }
                File.AppendAllText(path, $"{DateTime.Now:O} {message}{Environment.NewLine}");
            }
        }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }
    }
    internal static string ReadCurrentProcessLog()
    {
        List<KeyValuePair<string, long>> logs;
        lock (LogLock) logs = ProcessLogOffsets.ToList();
        var text = new System.Text.StringBuilder();
        foreach (var (path, offset) in logs)
        {
            try
            {
                using var stream = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete);
                stream.Seek(Math.Min(Math.Max(0, offset), stream.Length), SeekOrigin.Begin);
                using var reader = new StreamReader(stream, System.Text.Encoding.UTF8, detectEncodingFromByteOrderMarks: false);
                text.Append(reader.ReadToEnd());
            }
            catch (IOException) { }
            catch (UnauthorizedAccessException) { }
        }
        return text.ToString();
    }
    private static readonly object LogLock = new();
    internal static byte[] ReadEmbeddedEngine()
    {
        using var stream = Assembly.GetExecutingAssembly().GetManifestResourceStream("AirFlash.Engine.exe")
            ?? throw new FileNotFoundException(L.Get("The Rust audio engine is missing. Rebuild the complete release package."));
        var bytes = new byte[stream.Length];
        stream.ReadExactly(bytes);
        return bytes;
    }
    public static string ExtractEngine(string? cacheRoot = null)
    {
        var bytes = ReadEmbeddedEngine();
        var hash = Convert.ToHexString(SHA256.HashData(bytes)).ToLowerInvariant();
        cacheRoot ??= Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), Name);
        var directory = Path.Combine(cacheRoot, "engine", hash);
        Directory.CreateDirectory(directory);
        var target = Path.Combine(directory, "airflash-engine.exe");
        if (File.Exists(target) && Convert.ToHexString(SHA256.HashData(File.ReadAllBytes(target))).Equals(hash, StringComparison.OrdinalIgnoreCase)) return target;
        var temp = Path.Combine(directory, Guid.NewGuid().ToString("N") + ".tmp");
        try { File.WriteAllBytes(temp, bytes); File.Move(temp, target, true); }
        finally { if (File.Exists(temp)) File.Delete(temp); }
        return target;
    }
    public static void OpenLogs() { Directory.CreateDirectory(LogDirectory); Process.Start(new ProcessStartInfo(LogDirectory) { UseShellExecute = true }); }
}
