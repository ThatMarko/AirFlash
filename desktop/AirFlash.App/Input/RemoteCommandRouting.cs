using AirFlash.Core;
namespace AirFlash.App.Input;

internal static class RemoteCommandRouting
{
    internal static void Connect(SessionController session, Func<bool> enabled, Action<Action> dispatch,
        Action<int> pressKey, Action<RemoteCommand, Func<bool>> mediaSession)
    {
        session.OwnedRemoteCommandReceived += (command, current) =>
        {
            if (!enabled()) return;
            // The dispatcher or the media-session lookup can outlive this transport.
            bool CanApply() => current() && enabled();
            if (command.Name is "play" or "pause")
                mediaSession(command, CanApply);
            else if (command.VirtualKey is { } key)
                dispatch(() => { if (CanApply()) pressKey(key); });
        };
    }
}
