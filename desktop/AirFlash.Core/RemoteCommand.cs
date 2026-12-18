namespace AirFlash.Core;

/// <summary>
/// A command the receiver sent back over the event channel: the speaker's own
/// buttons, or a remote that talks to it.
/// </summary>
/// <remarks>
/// The engine already answers the acknowledgement, so nothing here has to reply.
/// The desktop routes explicit play and pause to the media session. It uses
/// media keys for toggle, stop and track navigation.
/// </remarks>
public sealed record RemoteCommand(string Name, double? Volume = null, string? Host = null)
{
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
    public static IReadOnlyList<RemoteCommand> Parse(System.Text.Json.JsonElement item)
    {
        var host = item.TryGetProperty("host", out var hostValue) && hostValue.ValueKind == System.Text.Json.JsonValueKind.String ? hostValue.GetString() : null;
        var volume = item.Number("volume");
        if (!item.TryGetProperty("commands", out var commands) || commands.ValueKind != System.Text.Json.JsonValueKind.Array)
            return [];
        return commands.EnumerateArray()
            .Where(command => command.ValueKind == System.Text.Json.JsonValueKind.String)
            .Select(command => new RemoteCommand(command.GetString()!, volume, host))
            .ToArray();
    }
}
