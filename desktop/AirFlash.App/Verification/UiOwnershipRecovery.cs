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
            var discovery = new MockDiscovery { Items = [receiver] }; var audio = new MockAudio(); var engine = new MockFactory();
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
            app.ReconnectCommand.Execute(null);
            await Until(() => engine.CreatedCount == 2 && app.Snapshot.State == PlaybackState.Streaming);
            Check(engine.Commands.Last(c => c.Text("command") == "start").GetProperty("params").Text("intent") == "manual"
                && !app.CanReconnect, code + " resumes only through manual reconnect", checks);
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
