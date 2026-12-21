namespace AirFlash.Core;

/// <summary>
/// The Windows volume of the default playback device: the level that the
/// keyboard volume keys, a volume knob and the taskbar flyout change.
/// </summary>
public interface ISystemVolumeSource
{
    /// <summary>Raised on any thread with the new level, 0–100.</summary>
    event Action<int>? SystemVolumeChanged;
    /// <summary>The current level, 0–100, or null when no playback device is available.</summary>
    Task<int?> GetSystemVolumeAsync();
}

public static class SystemVolume
{
    /// <summary>Windows reports the volume as a 0–1 scalar; receivers take a whole percentage.</summary>
    public static int FromScalar(float scalar)
        => float.IsFinite(scalar) ? (int)Math.Round(Math.Clamp(scalar, 0f, 1f) * 100, MidpointRounding.AwayFromZero) : 0;

    /// <summary>
    /// Receivers whose hardware volume must change so that the active session
    /// plays at <paramref name="level"/>. Native stereo pairs and single
    /// receivers have one group-level volume; software group members each have
    /// their own and all follow the same level. Receivers whose volume is not
    /// available yet, or already at the level, are skipped.
    /// </summary>
    public static IReadOnlyList<string> Targets(SessionSnapshot snapshot, int level)
    {
        level = Math.Clamp(level, 0, 100);
        if (snapshot.State is not (PlaybackState.Streaming or PlaybackState.Standby) || snapshot.Receiver is not { } receiver) return [];
        if (receiver.IsSoftwareGroup)
            return snapshot.MemberVolumes is { } members
                ? receiver.Members.Select(member => member.Id)
                    .Where(id => members.TryGetValue(id, out var state) && state.Available && state.Display != level).ToArray()
                : [];
        return snapshot.DeviceVolume is { Available: true } volume && volume.Display != level ? [receiver.Id] : [];
    }

    /// <summary>
    /// True once every volume in the session can be set, so a session that has
    /// just started is synchronized exactly once, after the receiver confirms
    /// that it accepts volume changes.
    /// </summary>
    public static bool Ready(SessionSnapshot snapshot)
    {
        if (snapshot.State is not (PlaybackState.Streaming or PlaybackState.Standby) || snapshot.Receiver is not { } receiver) return false;
        return receiver.IsSoftwareGroup
            ? receiver.Members.Length >= 2 && snapshot.MemberVolumes is { } members
                && receiver.Members.All(member => members.TryGetValue(member.Id, out var state) && state.Available)
            : snapshot.DeviceVolume is { Available: true };
    }
}
