using System.Text.Json;
namespace AirFlash.Core;

/// <summary>
/// Collects a diagnostic bundle that can be attached to an issue without leaking
/// the user's network or file system.
/// </summary>
/// <remarks>
/// The engine already redacts its own snapshot: hosts and paths become stable
/// pseudonyms and credential-looking fields are dropped. This class adds the parts
/// only the desktop knows — app version and runtime information — and writes one
/// JSON file. Raw application logs are not part of the export.
/// </remarks>
public static class DiagnosticExport
{
    /// <summary>Ask a running engine for its redacted session snapshot. Returns null
    /// when no engine is running; a diagnostics export must never fail because of
    /// that.</summary>
    public static Task<JsonElement?> SnapshotAsync(SessionController controller, CancellationToken cancellation = default)
    {
        ArgumentNullException.ThrowIfNull(controller);
        return controller.DiagnosticSnapshotAsync(cancellation);
    }

    /// <summary>Build a bundle from runtime information and a redacted snapshot.</summary>
    public static string Compose(string appVersion, string engineVersion, JsonElement? snapshot)
        => Compose(appVersion, engineVersion, snapshot, null);

    internal static string Compose(string appVersion, string engineVersion, JsonElement? snapshot,
        DiscoveryDiagnosticsSnapshot? discovery)
    {
        using var buffer = new MemoryStream();
        using (var writer = new Utf8JsonWriter(buffer, new JsonWriterOptions { Indented = true }))
        {
            writer.WriteStartObject();
            writer.WriteString("generated_at", DateTimeOffset.UtcNow.ToString("O"));
            writer.WriteString("app_version", appVersion);
            writer.WriteString("engine_version", engineVersion);
            writer.WriteString("os", Environment.OSVersion.VersionString);
            writer.WriteBoolean("os_64bit", Environment.Is64BitOperatingSystem);
            writer.WriteNumber("processor_count", Environment.ProcessorCount);
            if (snapshot is { } session) { writer.WritePropertyName("session"); session.WriteTo(writer); }
            if (discovery is not null)
            {
                const DiscoveryDemand allowed = DiscoveryDemand.Panel | DiscoveryDemand.Receivers | DiscoveryDemand.Startup | DiscoveryDemand.SoftwareStereo;
                // Treat optional providers as an input boundary. Only typed state
                // and fixed-format pseudonyms enter this shareable export.
                var history = (discovery.History ?? []).TakeLast(DiscoveryDiagnosticsSnapshot.HistoryCapacity)
                    .Where(entry => Enum.IsDefined(entry.Event) && Enum.IsDefined(entry.Reason) && Enum.IsDefined(entry.ServiceType))
                    .Select(entry => entry with
                    {
                        Demand = entry.Demand & allowed,
                        ServiceToken = SafeToken(entry.ServiceToken), DeviceToken = SafeToken(entry.DeviceToken),
                        StereoToken = SafeToken(entry.StereoToken), EndpointToken = SafeToken(entry.EndpointToken)
                    }).ToArray();
                writer.WritePropertyName("discovery");
                JsonSerializer.Serialize(writer, discovery with { Demand = discovery.Demand & allowed, History = history }, AppSettings.JsonOptions);
            }
            writer.WriteEndObject();
        }
        return System.Text.Encoding.UTF8.GetString(buffer.ToArray());
    }

    private static string? SafeToken(string? token) => token is { Length: 64 } && token.All(char.IsAsciiHexDigit) ? token : null;

    public static string Write(string directory, string content)
    {
        Directory.CreateDirectory(directory);
        var path = Path.Combine(directory, $"AirFlash-diagnostics-{DateTime.Now:yyyyMMdd-HHmmss}.json");
        File.WriteAllText(path, content);
        return path;
    }
}
