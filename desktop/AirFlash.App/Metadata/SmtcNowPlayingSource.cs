using AirFlash.Core;
using Windows.Media.Control;
namespace AirFlash.App.Metadata;

/// <summary>
/// Reads Now Playing from the Windows system media transport controls (SMTC).
/// </summary>
/// <remarks>
/// SMTC is the only supported way for a desktop process to see what the current
/// media app is playing; there is no Win32 equivalent. Every call is wrapped so an
/// environment that refuses the session request (no media app, policy, or a Windows
/// build without the contract) simply produces no metadata instead of failing the
/// stream.
///
/// The WinRT work runs synchronously on a thread-pool (MTA) thread rather than being
/// awaited. Awaiting the thumbnail stream resumes the continuation on an STA thread,
/// whose apartment cannot call back into the SMTC session: the follow-up
/// <see cref="GlobalSystemMediaTransportControlsSession.TryGetMediaPropertiesAsync"/>
/// then fails with RPC_E_WRONG_THREAD (a COMException with an empty message), and the
/// album cover is discarded. MTA threads share one apartment, so moving between pool
/// threads between polls is safe.
/// </remarks>
public sealed class SmtcNowPlayingSource(Action<string>? log = null, Func<long?>? artworkGeneration = null) : INowPlayingSource
{
    private GlobalSystemMediaTransportControlsSessionManager? _manager;
    private (long Generation, string App, string Title, string Artist, string Album)? _coverKey;
    private long _nextCoverCheck;
    private byte[]? _jpeg;
    public Task ExecuteAsync(RemoteCommand command, Func<bool> isCurrent, CancellationToken cancellation)
        => Task.Run(() => Execute(command, isCurrent, cancellation), cancellation);
    private void Execute(RemoteCommand command, Func<bool> isCurrent, CancellationToken cancellation)
    {
        try
        {
            if (!isCurrent()) return;
            _manager ??= GlobalSystemMediaTransportControlsSessionManager.RequestAsync().AsTask(cancellation).GetAwaiter().GetResult();
            if (!isCurrent()) return;
            var session = _manager.GetCurrentSession();
            if (session is null || !isCurrent()) return;
            if (command.Name == "play") session.TryPlayAsync().AsTask(cancellation).GetAwaiter().GetResult();
            else if (command.Name == "pause") session.TryPauseAsync().AsTask(cancellation).GetAwaiter().GetResult();
            else if (command.Name is "shuffle_next" or "repeat_next")
            {
                // Apps that do not expose the control get nothing, rather than a
                // request SMTC would refuse.
                var playback = session.GetPlaybackInfo();
                if (!isCurrent()) return;
                if (command.Name == "shuffle_next" && playback.Controls.IsShuffleEnabled)
                    session.TryChangeShuffleActiveAsync(playback.IsShuffleActive != true).AsTask(cancellation).GetAwaiter().GetResult();
                else if (command.Name == "repeat_next" && playback.Controls.IsRepeatEnabled)
                    session.TryChangeAutoRepeatModeAsync(playback.AutoRepeatMode switch
                    {
                        Windows.Media.MediaPlaybackAutoRepeatMode.List => Windows.Media.MediaPlaybackAutoRepeatMode.Track,
                        Windows.Media.MediaPlaybackAutoRepeatMode.Track => Windows.Media.MediaPlaybackAutoRepeatMode.None,
                        _ => Windows.Media.MediaPlaybackAutoRepeatMode.List,
                    }).AsTask(cancellation).GetAwaiter().GetResult();
            }
        }
        catch (OperationCanceledException) when (cancellation.IsCancellationRequested) { }
        catch (Exception error) { log?.Invoke($"Remote media command failed: {Detail(error)}"); }
    }
    public Task<NowPlaying?> ReadAsync(CancellationToken cancellation)
        => Task.Run(() => Read(cancellation), cancellation);
    private NowPlaying? Read(CancellationToken cancellation, bool readArtwork = true)
    {
        try
        {
            _manager ??= GlobalSystemMediaTransportControlsSessionManager.RequestAsync().AsTask(cancellation).GetAwaiter().GetResult();
            var session = _manager.GetCurrentSession();
            if (session is null) { _coverKey = null; _jpeg = null; return null; }
            var playback = session.GetPlaybackInfo();
            // Some players retain the last track properties after stopping.
            if (!HasMetadata(playback.PlaybackStatus)) { _coverKey = null; _jpeg = null; return null; }
            var properties = session.TryGetMediaPropertiesAsync().AsTask(cancellation).GetAwaiter().GetResult();
            var timeline = session.GetTimelineProperties();
            var playing = playback.PlaybackStatus == GlobalSystemMediaTransportControlsSessionPlaybackStatus.Playing;
            var rate = playback.PlaybackRate is double reportedRate && double.IsFinite(reportedRate) && reportedRate >= 0 ? reportedRate : 1d;
            var duration = Math.Max(0, (long)(timeline.EndTime - timeline.StartTime).TotalMilliseconds);
            var now = new AirFlash.Core.NowPlaying(
                properties.Title ?? "",
                properties.Artist ?? "",
                properties.AlbumTitle ?? "",
                properties.Genres?.FirstOrDefault() ?? "",
                playing,
                duration,
                // SMTC's position is as of LastUpdatedTime, which many apps only
                // refresh on play, pause or seek.
                AirFlash.Core.NowPlaying.CurrentPositionMs(
                    (long)(timeline.Position - timeline.StartTime).TotalMilliseconds,
                    duration, playing, timeline.LastUpdatedTime, DateTimeOffset.UtcNow, rate))
            { PlaybackRate = rate };
            if (!readArtwork || artworkGeneration?.Invoke() is not long generation || now.IsEmpty)
            {
                _coverKey = null; _jpeg = null;
                return now;
            }
            var key = (generation, session.SourceAppUserModelId, now.Title, now.Artist, now.Album);
            if (_coverKey != key) { _coverKey = key; _jpeg = null; _nextCoverCheck = 0; }
            if (Environment.TickCount64 >= _nextCoverCheck)
            {
                using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellation);
                timeout.CancelAfter(TimeSpan.FromSeconds(3));
                bool changed = false;
                try
                {
                    var image = properties.Thumbnail is { } thumb
                        ? PlayerArtworkReader.Read(thumb, timeout.Token) : null;
                    // A slow thumbnail can finish after the player has already switched tracks.
                    if (image is not null)
                    {
                        var current = _manager.GetCurrentSession();
                        changed = current is null || current.SourceAppUserModelId != session.SourceAppUserModelId
                            || current.GetPlaybackInfo().PlaybackStatus != playback.PlaybackStatus;
                        if (!changed)
                        {
                            var check = current!.TryGetMediaPropertiesAsync().AsTask(timeout.Token).GetAwaiter().GetResult();
                            changed = (check.Title ?? "") != now.Title || (check.Artist ?? "") != now.Artist || (check.AlbumTitle ?? "") != now.Album;
                        }
                    }
                    if (!changed)
                    {
                        if (image is null || !_jpeg.AsSpan().SequenceEqual(image)) _jpeg = image;
                        _nextCoverCheck = Environment.TickCount64 + (_jpeg is null ? 4000 : 30000);
                    }
                }
                catch (Exception error) when (!cancellation.IsCancellationRequested)
                {
                    _nextCoverCheck = Environment.TickCount64 + 10000;
                    log?.Invoke($"Player artwork unavailable: {Detail(error)}");
                }
                // Sample the new track once without waiting on another thumbnail.
                if (changed) return Read(cancellation, readArtwork: false);
            }
            return now with { ArtworkGeneration = generation, ArtworkJpeg = _jpeg };
        }
        catch (OperationCanceledException) { throw; }
        catch (Exception error)
        {
            // A transient read error gives the pump no new observation.
            // Forget the manager so a later poll can recreate it after the media
            // session restarts.
            _manager = null;
            throw new IOException(L.Format("Now Playing source unavailable: {0}", Detail(error)), error);
        }
    }

    internal static bool HasMetadata(GlobalSystemMediaTransportControlsSessionPlaybackStatus status) =>
        status is not (GlobalSystemMediaTransportControlsSessionPlaybackStatus.Stopped or GlobalSystemMediaTransportControlsSessionPlaybackStatus.Closed);

    // Keep the HRESULT and type in the log: WinRT failures often carry no message.
    private static string Detail(Exception error) => $"{error.GetType().Name} 0x{error.HResult:X8} {error.Message}".TrimEnd();
}
