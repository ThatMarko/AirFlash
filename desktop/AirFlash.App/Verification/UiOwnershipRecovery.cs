using System.Windows;
using System.Windows.Threading;
using AirFlash.App.ViewModels;
using AirFlash.Core;
using static AirFlash.App.Verification.UiSmoke;
namespace AirFlash.App.Verification;

internal static class UiOwnershipRecovery
{
    public static async Task RunAsync(List<string> checks)
    {
        await VerifyDefaultChangeAsync(checks, finishDuringPair: false);
        await VerifyDefaultChangeAsync(checks, finishDuringPair: true);
        foreach (var code in new[] { "preempted", "ownership_unconfirmed" })
        {
            var store = new MemoryStore();
            var settings = store.Load(); settings.AutoConnectOnDiscover = true;
            settings.ForceReconnect = true; settings.MuteWhileStreaming = true; store.Save(settings);
            var receiver = new Receiver("ownership-test", "Ownership test", "192.0.2.10");
            var discovery = new MockDiscovery { Items = [receiver] }; var audio = new MockAudio(); var engine = new MockFactory { PeriodicMetrics = false };
            await using var app = new AppViewModel(store, discovery, new MockAutostart(), audio, engine, Application.Current.Dispatcher);
            app.SetPanelVisible(true); app.Start(); await app.Startup;
            await app.TryAutoConnectAsync();
            await Until(() => app.Snapshot.State == PlaybackState.Streaming);
            Check(engine.Commands.Single(c => c.Text("command") == "start").GetProperty("params").Text("intent") == "automatic",
                "discovery connection carries automatic intent", checks);
            var restores = audio.Restores;
            engine.EmitEvent!(new { @event = "error", code, host = receiver.Address, channel = "preemption", retryable = false, message = "synthetic ownership loss" });
            await Until(() => app.CanReconnect && !app.Snapshot.IsActive && audio.Restores > restores);
            Check(app.Snapshot.State == (code == "preempted" ? PlaybackState.Preempted : PlaybackState.Error),
                code + " exposes manual reconnect and restores local audio", checks);
            discovery.Publish(); await app.TryAutoConnectAsync();
            var baseline = app.Settings.Clone(); var draft = baseline.Clone(); draft.AutoConnectOnDiscover = false;
            await app.ApplyAsync(baseline, draft);
            baseline = app.Settings.Clone(); draft = baseline.Clone(); draft.AutoConnectOnDiscover = true;
            await app.ApplyAsync(baseline, draft); discovery.Publish(); await app.TryAutoConnectAsync();
            Check(engine.CreatedCount == 1 && app.CanReconnect,
                code + " survives rediscovery and automatic-connection settings refresh", checks);

            var notified = false;
            app.PropertyChanged += (_, args) => notified |= args.PropertyName == nameof(app.CanReconnect);
            discovery.Items = [];
            discovery.Publish();
            await Until(() => !app.AllReceivers.Any(r => r.Online));
            Check(notified && !app.CanReconnect && !app.ReconnectCommand.CanExecute(null),
                code + " hides reconnect while the receiver is missing", checks);

            var moved = receiver with { Address = "192.0.2.11", Port = 7001 };
            notified = false;
            discovery.Items = [moved];
            discovery.Publish();
            await Until(() => app.AllReceivers.Any(r => r.Online && r.Port == moved.Port));
            Check(notified && app.CanReconnect && app.ReconnectCommand.CanExecute(null),
                code + " offers reconnect when the receiver returns", checks);
            var saving = store.SaveEntered = new(TaskCreationOptions.RunContinuationsAsynchronously);
            var finish = store.SaveGate = new(TaskCreationOptions.RunContinuationsAsynchronously);
            baseline = app.Settings.Clone(); draft = baseline.Clone(); draft.AutoConnectOnDiscover = false;
            var apply = app.ApplyAsync(baseline, draft);
            try
            {
                await saving.Task.WaitAsync(TimeSpan.FromSeconds(5));
                app.ReconnectCommand.Execute(null);
                Check(!app.ReconnectCommand.CanExecute(null) && engine.CreatedCount == 1,
                    code + " waits for an earlier settings save", checks);
            }
            finally { finish.TrySetResult(); }
            await apply;
            await Until(() => engine.CreatedCount == 2 && app.Snapshot.State == PlaybackState.Streaming);
            var start = engine.Commands.Last(c => c.Text("command") == "start").GetProperty("params");
            Check(start.Text("intent") == "manual" && !app.CanReconnect, code + " resumes only through manual reconnect", checks);
            var peer = start.GetProperty("peers").EnumerateArray().Single();
            Check(peer.Text("host") == moved.Address && peer.GetProperty("port").GetInt32() == moved.Port,
                code + " reconnect uses the current address and port", checks);

            engine.EmitEvent!(new { @event = "error", code, channel = "preemption", retryable = false, message = "lost ownership again" });
            await Until(() => app.CanReconnect);
            var entered = store.SaveEntered = new(TaskCreationOptions.RunContinuationsAsynchronously);
            var release = store.SaveGate = new(TaskCreationOptions.RunContinuationsAsynchronously);
            var other = new Receiver("other", "Other", "192.0.2.12");
            var pair = code == "preempted";
            Task reconnect;
            try
            {
                app.MasterVolume = 37;
                reconnect = app.ToggleAsync(moved);
                await entered.Task.WaitAsync(TimeSpan.FromSeconds(5));
                if (pair)
                {
                    await app.Session.PairAsync(other, app.Settings.Clone(), (_, _) => Task.FromResult<string?>(null));
                    await Until(() => engine.Commands.Any(c => c.Text("command") == "pair"));
                }
                else
                {
                    discovery.Items = [];
                    discovery.Publish();
                    await Application.Current.Dispatcher.InvokeAsync(() => { }, DispatcherPriority.ApplicationIdle);
                }
            }
            finally { release.TrySetResult(); }
            await reconnect.WaitAsync(TimeSpan.FromSeconds(5));
            await Until(() => pair ? app.Snapshot.State == PlaybackState.Pairing : !app.AllReceivers.Any(r => r.Online));
            Check(store.Saved.MasterVolume == 37 && engine.Commands.Count(c => c.Text("command") == "start") == 2
                && (pair ? app.Snapshot.Receiver?.Id == other.Id : !app.CanReconnect && app.Session.RequiresManualReconnect),
                code + " delayed reconnect respects " + (pair ? "newer pairing" : "receiver absence"), checks);
        }
    }
    private static async Task VerifyDefaultChangeAsync(List<string> checks, bool finishDuringPair)
    {
        var audio = new MockAudio();
        var engine = new MockFactory { PeriodicMetrics = false };
        var receiver = new Receiver("same-id", "Receiver", "192.0.2.1");
        var selected = finishDuringPair ? new Receiver("selected", "Selected", "192.0.2.2", 7001) : receiver;
        await using var app = new AppViewModel(new MemoryStore(), new MockDiscovery(), new MockAutostart(),
            audio, engine, Application.Current.Dispatcher);
        Task Streaming(int starts) => Until(() =>
            engine.Commands.Count(c => c.Text("command") == "start") == starts &&
            app.Snapshot.State == PlaybackState.Streaming && ReferenceEquals(app.Snapshot, app.Session.Snapshot));
        async Task BeginPairAsync(int number)
        {
            engine.EmitEvent = null;
            await app.Session.PairAsync(selected, app.Settings.Clone(), (_, _) => Task.FromResult<string?>(null));
            await Until(() => engine.EmitEvent is not null && app.Snapshot.State == PlaybackState.Pairing &&
                engine.Commands.Count(c => c.Text("command") == "pair") == number);
        }
        app.Start();
        await app.Startup;
        await app.Session.StartAsync(receiver, app.Settings.Clone());
        await Streaming(1);
        var lookup = new TaskCompletionSource<string?>(TaskCreationOptions.RunContinuationsAsynchronously);
        var entered = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        audio.DefaultLookup = () => { entered.TrySetResult(); return lookup.Task; };
        var pending = app.OnEndpointsChangedAsync();
        SessionController.AutomaticRequest paired;
        try
        {
            await entered.Task.WaitAsync(TimeSpan.FromSeconds(5));
            // Pairing from Settings goes straight to the controller, outside the panel's settings gate.
            await BeginPairAsync(1);
            paired = app.Session.CaptureAutomaticRequest();
            if (finishDuringPair)
            {
                audio.DefaultEndpoint = "endpoint-b";
                lookup.TrySetResult(audio.DefaultEndpoint);
                await pending.WaitAsync(TimeSpan.FromSeconds(5));
                Check(app.Session.CaptureAutomaticRequest() == paired && engine.CreatedCount == 2
                    && app.Session.Snapshot.State == PlaybackState.Pairing,
                    "a lookup from previous playback leaves the new pairing in progress", checks);
            }
            engine.EmitEvent!(new { @event = "paired" });
            await Streaming(2);
        }
        finally
        {
            audio.DefaultLookup = null;
            audio.DefaultEndpoint = "endpoint-b";
            lookup.TrySetResult(audio.DefaultEndpoint);
        }
        await pending.WaitAsync(TimeSpan.FromSeconds(5));
        if (finishDuringPair) await app.OnEndpointsChangedAsync();
        Check(engine.CreatedCount == 3 && app.Session.Snapshot.State == PlaybackState.Streaming
            && app.Session.CaptureAutomaticRequest() == paired,
            finishDuringPair ? "repeating a default first observed during pairing keeps the resulting stream"
                : "an old endpoint lookup cannot restart a replacement with the same receiver ID", checks);
        if (finishDuringPair) audio.DefaultEndpoint = "endpoint-c";
        await app.OnEndpointsChangedAsync();
        await Streaming(3);
        await app.OnEndpointsChangedAsync();
        var peer = engine.Commands.Last(c => c.Text("command") == "start").GetProperty("params").GetProperty("peers")[0];
        Check(engine.CreatedCount == 4 && app.Session.Snapshot.Receiver?.Id == selected.Id
            && peer.Text("host") == selected.Address && peer.Integer("port") == selected.Port,
            "the current owner handles the endpoint change exactly once for " + selected.Id, checks);
        if (finishDuringPair) return;

        await BeginPairAsync(2);
        audio.DefaultEndpoint = "endpoint-a";
        await app.OnEndpointsChangedAsync();
        engine.EmitEvent!(new { @event = "paired" });
        await Streaming(4);
        await app.OnEndpointsChangedAsync();
        Check(engine.CreatedCount == 6, "a default observed during pairing does not restart the resulting stream", checks);
        await app.StopAsync();
        var restored = audio.Restores;
        await app.OnEndpointsChangedAsync();
        Check(audio.Restores == restored + 1, "an idle endpoint notification still retries local mute restoration", checks);
    }
    private static void Check(bool condition, string name, List<string> checks)
    {
        if (!condition) throw new InvalidOperationException(name);
        checks.Add(name);
    }
    private static async Task Until(Func<bool> condition)
    {
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(8));
        while (!condition()) await Task.Delay(20, timeout.Token);
        await Application.Current.Dispatcher.InvokeAsync(() => { }, DispatcherPriority.ApplicationIdle);
    }
}
