using AirFlash.Core;

namespace AirFlash.Tests;

internal static class TestSessionController
{
    // A controller otherwise appends every completed attempt to the user's session log.
    internal static SessionController Create(IEngineFactory factory, IAudioService audio,
        Action<string>? log = null, SessionTiming? timing = null,
        Action<DesktopSessionRecord>? sessionRecords = null, TimeProvider? clock = null)
        => new(factory, audio, log, timing, sessionRecords ?? (_ => { }), clock);
}
