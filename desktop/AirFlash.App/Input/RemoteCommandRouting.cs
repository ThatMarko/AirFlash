using AirFlash.Core;
namespace AirFlash.App.Input;

internal static class RemoteCommandRouting
{
    internal static void Connect(SessionController session, Func<bool> enabled, Action<Action> dispatch,
        Action<int> pressKey, Action<RemoteCommand, Func<bool>> mediaSession,
        Action<int> adjustVolume, Action<Func<bool>> toggleMute)
    {
        session.OwnedRemoteCommandReceived += (command, current) =>
        {
            if (!enabled()) return;
            // The dispatcher or the media-session lookup can outlive this transport.
            bool CanApply() => current() && enabled();
            if (command.Target == RemoteCommandTarget.MediaSession)
                mediaSession(command, CanApply);
            else if (command.VirtualKey is { } key)
                dispatch(() => { if (CanApply()) pressKey(key); });
            else if (command.Target == RemoteCommandTarget.MasterVolume)
                dispatch(() => { if (CanApply()) adjustVolume(command.VolumeDelta); });
            else if (command.Target == RemoteCommandTarget.Mute)
                dispatch(() => { if (CanApply()) toggleMute(CanApply); });
        };
    }

    // A disabled control has no action. Recheck ownership after looking up
    // the player's controls and immediately before invoking the selected one.
    internal static void ApplyPlayerCommand(RemoteCommand command, Func<bool> current,
        Action? play, Action? pause, Action? shuffle, Action? repeat)
    {
        var apply = command.Name switch
        {
            "play" => play,
            "pause" => pause,
            "shuffle_next" => shuffle,
            "repeat_next" => repeat,
            _ => null,
        };
        if (apply is not null && current()) apply();
    }
}
