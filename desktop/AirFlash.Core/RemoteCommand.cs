using System.Text.Json;
namespace AirFlash.Core;

public enum RemoteCommandTarget { None, MediaSession, MediaKey, MasterVolume, Mute }

/// <summary>
/// A command the receiver sent back over the event channel: the speaker's own
/// buttons, or a remote that talks to it.
/// </summary>
/// <remarks>
/// The engine already answers the acknowledgement, so nothing here has to reply.
/// Play, pause, shuffle and repeat use the current media session. Toggle,
/// stop and track navigation use media keys. Relative steps and mute affect
/// AirFlash's own stream. An absolute level is only an observation because
/// receiver volume is already reported through device_volume.
/// </remarks>
public sealed record RemoteCommand(string Name, double? Volume = null, string? Host = null)
{
    public const int VolumeStep = 5;
    public int VolumeDelta => Name switch { "volume_up" => VolumeStep, "volume_down" => -VolumeStep, _ => 0 };

    public RemoteCommandTarget Target => Name switch
    {
        "play" or "pause" or "shuffle_next" or "repeat_next" => RemoteCommandTarget.MediaSession,
        "mute" => RemoteCommandTarget.Mute,
        "volume_up" or "volume_down" => RemoteCommandTarget.MasterVolume,
        _ when VirtualKey is not null => RemoteCommandTarget.MediaKey,
        _ => RemoteCommandTarget.None,
    };

    /// <summary>Virtual-key code for `SendInput`, or null when the command has no
    /// mapped media key. Receiver volume reports never set Windows volume.</summary>
    public int? VirtualKey => Name switch
    {
        "toggle" => 0xB3,                       // VK_MEDIA_PLAY_PAUSE
        "stop" => 0xB2,                          // VK_MEDIA_STOP
        "next" => 0xB0,                         // VK_MEDIA_NEXT_TRACK
        "previous" => 0xB1,                      // VK_MEDIA_PREV_TRACK
        _ => null,
    };
    public static IReadOnlyList<RemoteCommand> Parse(JsonElement item)
    {
        if (item.ValueKind != JsonValueKind.Object) return [];
        var host = item.TryGetProperty("host", out var hostValue) && hostValue.ValueKind == JsonValueKind.String ? hostValue.GetString() : null;
        var volume = item.Number("volume");
        if (volume is not (>= 0 and <= 1)) volume = null;
        if (item.TryGetProperty("commands", out var commands))
        {
            if (commands.ValueKind != JsonValueKind.Array) return [];
            if (commands.GetArrayLength() > 0)
                return commands.EnumerateArray()
                    .Where(command => command.ValueKind == JsonValueKind.String)
                    .Select(command => new RemoteCommand(command.GetString()!, volume, host))
                    .ToArray();
        }
        return volume is null ? [] : [new RemoteCommand("volume", volume, host)];
    }

    // Compare any supplied identity with the peers sent to this engine, even
    // when discovery has since renamed the receiver or changed its address.
    internal static bool MatchesPeer(JsonElement item, IReadOnlyDictionary<string, string> hosts)
    {
        var hasHost = item.TryGetProperty("host", out _);
        if (!item.TryGetProperty("receiver_id", out _))
            return !hasHost || hosts.Values.Contains(item.Text("host"));
        return hosts.TryGetValue(item.Text("receiver_id"), out var host)
            && (!hasHost || host == item.Text("host"));
    }
}
