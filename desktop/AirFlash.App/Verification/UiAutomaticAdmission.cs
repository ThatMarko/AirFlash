using System.Windows;
using System.Windows.Threading;
using AirFlash.App.ViewModels;
using AirFlash.Core;
using static AirFlash.App.Verification.UiSmoke;

namespace AirFlash.App.Verification;

internal static class UiAutomaticAdmission
{
    public static async Task RunAsync(List<string> checks)
    {
        foreach (var edit in new[] { "remove", "address", "port", "hide", "rename" })
            await VerifyQueuedManualPlayAsync(edit, checks);
        await VerifySupersededPlayAsync(duringCleanup: false, checks);
        await VerifySupersededPlayAsync(duringCleanup: true, checks);
        foreach (var change in new[] { "pair", "stop", "absent", "disabled", "duplicate" })
            await VerifyAsync(change, checks);
        await VerifyStopAndApplyAsync(stopDuringSave: false, checks);
        await VerifyStopAndApplyAsync(stopDuringSave: true, checks);
        await VerifyLatencyDuringDiscoverySaveAsync(checks, promoteActive: false);
        await VerifyLatencyDuringDiscoverySaveAsync(checks, promoteActive: true);
        await VerifyLatencyDuringDiscoverySaveAsync(checks, promoteActive: true, editGain: true);
        await VerifySupersededLatencyAsync(checks, duringRestart: false);
        await VerifySupersededLatencyAsync(checks, duringRestart: true);
        await VerifyDelayedSettingsAsync(checks, volumeOnly: true, replace: false);
        await VerifyDelayedSettingsAsync(checks, volumeOnly: true);
        await VerifyDelayedSettingsAsync(checks, volumeOnly: false);
        await VerifyQuitAsync(switching: false, checks);
        await VerifyQuitAsync(switching: false, checks, queued: true);
        await VerifyQuitAsync(switching: true, checks);
    }

    private static async Task VerifyQuitAsync(bool switching, List<string> checks, bool queued = false)
    {
        var dispatcher = Application.Current.Dispatcher;
        var limit = TimeSpan.FromSeconds(6);
        var store = new MemoryStore();
        var current = new Receiver("current", "Current", "192.0.2.1");
        var replacement = new Receiver("next", "Next", "192.0.2.2");
        var discovery = new MockDiscovery { Items = [current, replacement] };
        var engine = new MockFactory();
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(), engine, dispatcher);
        var catalog = Signal();
        app.CatalogChanged += () => catalog.TrySetResult();
        discovery.Publish();
        await catalog.Task.WaitAsync(limit);
        var started = Signal();
        app.Session.Changed += state => { if (state.State == PlaybackState.Streaming) started.TrySetResult(); };
        await app.ToggleAsync(current);
        await started.Task.WaitAsync(limit);
        await dispatcher.InvokeAsync(() => { }, DispatcherPriority.ApplicationIdle);
        if (switching)
        {
            var stopping = engine.StopEntered = Signal();
            var cleanup = engine.StopGate = Signal();
            var change = app.ToggleAsync(replacement);
            try
            {
                await stopping.Task.WaitAsync(limit);
                app.BeginShutdown();
            }
            finally { cleanup.TrySetResult(); }
            await change.WaitAsync(limit);
            await app.DisposeAsync().AsTask().WaitAsync(limit);
            if (engine.CreatedCount != 1 || store.Saved.LastReceiverId != current.Id)
                throw new InvalidOperationException("Quit persisted or started the rejected replacement.");
            checks.Add("Quit during receiver cleanup preserves the last admitted receiver");
            return;
        }
        var owner = app.Session.CaptureAutomaticRequest().Generation;
        using var editor = new SettingsViewModel(app);
        editor.Draft.LatencyMode = "custom";
        editor.Draft.CustomBufferMs = 150;
        editor.Draft.AutoConnectOnDiscover = true;
        var entered = store.SaveEntered = Signal();
        var release = store.SaveGate = Signal();
        var volumeSave = Task.CompletedTask;
        Task<bool> apply;
        try
        {
            if (queued)
            {
                app.MasterVolume = 37;
                volumeSave = app.FlushVolumeAsync();
                await entered.Task.WaitAsync(limit);
            }
            apply = editor.ApplyAsync();
            if (!queued) await entered.Task.WaitAsync(limit);
            app.BeginShutdown();
            if (editor.ApplicationCompleted.IsCompleted || !app.IsClosing)
                throw new InvalidOperationException("Quit must close admission before waiting for Apply.");
        }
        finally { release.TrySetResult(); }
        await volumeSave.WaitAsync(limit);
        if (!await apply.WaitAsync(limit) || store.Saved.LatencyMode != "custom" || app.Settings.CustomBufferMs != 150)
            throw new InvalidOperationException(queued ? "Quit lost Apply queued behind a volume save." : "Quit lost a settings save already in progress.");
        if (queued && (store.Saved.MasterVolume != 37 || store.Saved.CustomBufferMs != 150))
            throw new InvalidOperationException("Quit must preserve both the volume and the queued settings edit.");
        var row = app.Receivers.Single(r => r.Receiver.Id == current.Id);
        if (app.Session.CaptureAutomaticRequest().Generation != owner || app.Snapshot.State != PlaybackState.Streaming
            || row.PlaybackCommand != app.StopCommand || !row.PlaybackCommand.CanExecute(null))
            throw new InvalidOperationException("Apply replaced the active connection or hid Stop during Quit.");
        await app.StopAsync().WaitAsync(limit);
        await app.TryAutoConnectAsync();
        await app.ToggleAsync(current);
        if (app.Snapshot.State != PlaybackState.Idle || row.PlaybackCommand.CanExecute(null) || engine.CreatedCount != 1)
            throw new InvalidOperationException("Playback was readmitted during Quit.");
        checks.Add(queued ? "Quit preserves Apply queued behind a volume save without restarting playback"
            : "Quit preserves the pending save and Stop without admitting replacement playback");
    }

    private static async Task VerifySupersededLatencyAsync(List<string> checks, bool duringRestart)
    {
        var active = new Receiver("active", "Active", "192.0.2.20");
        var store = new MemoryStore();
        var settings = store.Load();
        settings.LatencyMode = "normal";
        settings.Options(active.Id).LastVolume = 28;
        store.Save(settings);
        var engine = new MockFactory { PeriodicMetrics = false };
        await using var app = new AppViewModel(store, new MockDiscovery(), new MockAutostart(), new MockAudio(),
            engine, Application.Current.Dispatcher);
        var entered = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var release = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var limit = TimeSpan.FromSeconds(5);
        var started = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var updated = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        app.Session.Changed += state =>
        {
            if (state.State != PlaybackState.Streaming) return;
            if (state.TargetLatency == 120) updated.TrySetResult();
            else started.TrySetResult();
        };
        await app.Session.StartAsync(active, settings);
        await started.Task.WaitAsync(limit);
        await Dispatcher.Yield(DispatcherPriority.ApplicationIdle);
        if (duringRestart) { engine.StopEntered = entered; engine.StopGate = release; }
        else { store.SaveEntered = entered; store.SaveGate = release; }
        app.LatencyMode = "buffered";
        var first = app.FlushVolumeAsync();
        try
        {
            await entered.Task.WaitAsync(limit);
            app.LatencyMode = "realtime";
        }
        finally { release.TrySetResult(); }
        await first.WaitAsync(limit);
        await app.FlushVolumeAsync().WaitAsync(limit);
        await updated.Task.WaitAsync(limit);
        if (engine.CreatedCount != (duringRestart ? 3 : 2) || store.Saved.LatencyMode != "realtime")
            throw new InvalidOperationException("A second panel edit must reach playback without an obsolete restart.");
        checks.Add(duringRestart ? "latency changes follow a pending settings restart"
            : "a superseded panel save cannot restart playback");
    }

    private static async Task VerifyLatencyDuringDiscoverySaveAsync(List<string> checks, bool promoteActive, bool editGain = false)
    {
        var active = promoteActive ? new Receiver("192.0.2.10:7000", "Speaker", "192.0.2.10")
            : new Receiver("active", "Active", "192.0.2.20");
        var promoted = new Receiver("aabbccddee01", "Other", "192.0.2.10") { DeviceId = "aabbccddee01" };
        var store = new MemoryStore();
        var settings = store.Load();
        settings.LatencyMode = "normal";
        settings.Options(active.Id).LastVolume = 28;
        settings.Options("192.0.2.10:7000").Hidden = true;
        store.Save(settings);
        var discovery = new MockDiscovery { Items = promoteActive ? [promoted] : [active, promoted] };
        var engine = new MockFactory { PeriodicMetrics = false };
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(),
            engine, Application.Current.Dispatcher);
        var started = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var restarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        app.Session.Changed += state =>
        {
            if (state.State != PlaybackState.Streaming) return;
            if (state.TargetLatency == 500) restarted.TrySetResult();
            else started.TrySetResult();
        };
        await app.Session.StartAsync(active, settings);
        await started.Task.WaitAsync(TimeSpan.FromSeconds(5));
        await Dispatcher.Yield(DispatcherPriority.ApplicationIdle);
        var saved = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        app.CatalogChanged += () =>
        {
            if (editGain) app.MasterVolume = 37;
            saved.TrySetResult();
        };
        app.LatencyMode = "buffered";
        discovery.Publish();
        await saved.Task.WaitAsync(TimeSpan.FromSeconds(5));
        if (editGain) await app.FlushVolumeAsync().WaitAsync(TimeSpan.FromSeconds(5));
        await restarted.Task.WaitAsync(TimeSpan.FromSeconds(5));
        await app.FlushVolumeAsync();
        if (engine.CreatedCount != 2 || store.Saves != (editGain ? 2 : 1) || !store.Saved.ReadOptions(promoted.Id).Hidden
            || store.Saved.LatencyMode != "buffered" || app.Session.Snapshot.TargetLatency != 500)
            throw new InvalidOperationException("Discovery must save and apply the pending latency change exactly once.");
        if (promoteActive && app.Session.Snapshot.Receiver?.Id != promoted.Id)
            throw new InvalidOperationException("The latency restart must use the promoted identity.");
        if (editGain && (store.Saved.MasterVolume != 37 ||
            engine.Commands.Last(c => c.Text("command") == "start").GetProperty("params").Number("gain") != .37))
            throw new InvalidOperationException("An edit during promotion must retain both gain and latency.");
        checks.Add(editGain ? "a gain edit during discovery keeps the saved latency"
            : promoteActive ? "the panel restarts with the promoted receiver"
            : "an unrelated receiver promotion preserves the pending panel latency edit");
    }

    private static async Task VerifyDelayedSettingsAsync(List<string> checks, bool volumeOnly, bool replace = true)
    {
        var store = new MemoryStore();
        var receiver = new Receiver("same-id", "Speaker", "192.0.2.12");
        var initial = store.Load();
        initial.Options(receiver.Id).LastVolume = 28;
        store.Save(initial);
        var engine = new MockFactory { PeriodicMetrics = false };
        await using var app = new AppViewModel(store, new MockDiscovery(), new MockAutostart(), new MockAudio(),
            engine, Application.Current.Dispatcher);
        var started = Signal();
        app.Session.Changed += state => { if (state.State == PlaybackState.Streaming) started.TrySetResult(); };
        var live = app.Settings.Clone();
        if (!replace)
        {
            live.Options(receiver.Id).LatencyMode = "custom";
            live.Options(receiver.Id).CustomBufferMs = 333;
        }
        await app.Session.StartAsync(receiver, live);
        await started.Task.WaitAsync(TimeSpan.FromSeconds(5));
        var entered = store.SaveEntered = Signal();
        var release = store.SaveGate = Signal();
        var baseline = app.Settings.Clone();
        var draft = baseline.Clone();
        draft.MasterVolume = 37;
        if (volumeOnly) app.MasterVolume = 37;
        Task save = volumeOnly ? app.FlushVolumeAsync() : app.ApplyAsync(baseline, draft);
        try
        {
            await entered.Task.WaitAsync(TimeSpan.FromSeconds(5));
            if (!replace) app.Session.InvalidateAutomaticRequests();
            else
            {
                started = Signal();
                var replacement = baseline.Clone();
                replacement.Options(receiver.Id).LatencyMode = "custom";
                replacement.Options(receiver.Id).CustomBufferMs = 333;
                await app.Session.StartAsync(receiver with { Port = 7010 }, replacement);
                await started.Task.WaitAsync(TimeSpan.FromSeconds(5));
            }
        }
        finally { release.TrySetResult(); }
        await save.WaitAsync(TimeSpan.FromSeconds(5));
        bool Gained() => engine.Commands.Any(command => command.Text("command") == "set_gain"
            && command.GetProperty("params").Number("gain") == .37);
        if (store.Saves != 1 || store.Saved.MasterVolume != 37 || Gained())
            throw new InvalidOperationException("The delayed save sent a stale gain or lost the saved preference.");
        if (volumeOnly)
        {
            await app.FlushVolumeAsync();
            if (store.Saves != 1 || !Gained() || (!replace && (engine.CreatedCount != 1 || app.Session.Snapshot.TargetLatency != 333)))
                throw new InvalidOperationException("A current retry must apply the saved gain without saving twice.");
        }
        if (replace && (engine.CreatedCount != 2 || app.Session.Snapshot.Receiver?.Port != 7010 || app.Session.Snapshot.TargetLatency != 333))
            throw new InvalidOperationException("A delayed settings save replaced a newer same-ID session.");
        checks.Add(volumeOnly ? "a fresh gain update consumes a deferred save once" : "Apply preserves a newer same-ID session");
    }

    private static async Task VerifyStopAndApplyAsync(bool stopDuringSave, List<string> checks)
    {
        var dispatcher = Application.Current.Dispatcher;
        var store = new MemoryStore();
        var candidate = new Receiver("candidate", "Candidate", "192.0.2.1");
        var discovery = new MockDiscovery { Items = [candidate] };
        var engine = new MockFactory();
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(), engine, dispatcher);
        var catalog = Signal();
        app.CatalogChanged += () => catalog.TrySetResult();
        discovery.Publish();
        await catalog.Task.WaitAsync(TimeSpan.FromSeconds(5));
        var started = Signal();
        app.Session.Changed += state => { if (state.State == PlaybackState.Streaming) started.TrySetResult(); };
        await app.ToggleAsync(candidate);
        await started.Task.WaitAsync(TimeSpan.FromSeconds(5));
        await dispatcher.InvokeAsync(() => { }, DispatcherPriority.ApplicationIdle);
        if (!app.StopCommand.CanExecute(null) || store.Saved.AutoConnectOnDiscover)
            throw new InvalidOperationException("Expected active manual playback with auto-connect disabled.");
        var baseline = app.Settings.Clone();
        var draft = baseline.Clone();
        draft.AutoConnectOnDiscover = true;
        if (!stopDuringSave) await app.StopAsync();
        var entered = store.SaveEntered = Signal();
        var release = store.SaveGate = Signal();
        var apply = app.ApplyAsync(baseline, draft);
        try
        {
            await entered.Task.WaitAsync(TimeSpan.FromSeconds(5));
            if (stopDuringSave) await app.StopAsync().WaitAsync(TimeSpan.FromSeconds(5));
            if (app.Session.Snapshot.State != PlaybackState.Idle) throw new InvalidOperationException("Stop did not finish.");
        }
        finally { release.TrySetResult(); }
        await apply.WaitAsync(TimeSpan.FromSeconds(8));
        if (!store.Saved.AutoConnectOnDiscover) throw new InvalidOperationException("Apply was not persisted.");
        var resumed = Signal();
        app.Session.Changed += state => { if (state.State == PlaybackState.Streaming) resumed.TrySetResult(); };
        await app.TryAutoConnectAsync().WaitAsync(TimeSpan.FromSeconds(5));
        if (app.Session.Snapshot.IsActive && app.Session.Snapshot.State != PlaybackState.Streaming)
            await resumed.Task.WaitAsync(TimeSpan.FromSeconds(5));
        var starts = engine.Commands.Count(command => command.Text("command") == "start");
        var stateAfter = app.Session.Snapshot.State;
        var order = stopDuringSave ? "during-save" : "before-apply";
        if (starts != (stopDuringSave ? 1 : 2) ||
            stateAfter != (stopDuringSave ? PlaybackState.Idle : PlaybackState.Streaming))
            throw new InvalidOperationException($"Stop {order}: saved auto-connect={store.Saved.AutoConnectOnDiscover}, engine starts={starts}, state={stateAfter}.");
        checks.Add($"Stop {order} preserved the newer intent; engine starts={starts}.");
    }

    private static async Task VerifyAsync(string change, List<string> checks)
    {
        var dispatcher = Application.Current.Dispatcher;
        var store = new MemoryStore();
        var settings = store.Load();
        settings.AutoConnectOnDiscover = true;
        settings.LastReceiverId = "previous";
        store.Save(settings);
        var discovery = new MockDiscovery { Items = [new("candidate", "Candidate", "192.0.2.1")] };
        var engine = new MockFactory();
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(), engine, dispatcher);
        var catalog = Signal();
        app.CatalogChanged += () => catalog.TrySetResult();
        discovery.Publish();
        await catalog.Task.WaitAsync(TimeSpan.FromSeconds(5));
        await dispatcher.InvokeAsync(() => { }, DispatcherPriority.ApplicationIdle);

        var entered = store.SaveEntered = Signal();
        var release = store.SaveGate = Signal();
        app.MasterVolume = 37;
        var automatic = app.TryAutoConnectAsync();
        Task subsequent = Task.CompletedTask;
        try
        {
            await entered.Task.WaitAsync(TimeSpan.FromSeconds(5));
            switch (change)
            {
                case "pair":
                    await app.Session.PairAsync(new("manual", "Manual", "192.0.2.2"), app.Settings.Clone(),
                        (_, _) => Task.FromResult<string?>(null));
                    break;
                case "stop": await app.StopAsync(); break;
                case "absent":
                    discovery.Items = [];
                    discovery.Publish();
                    break;
                case "disabled":
                    var draft = app.Settings.Clone();
                    draft.AutoConnectOnDiscover = false;
                    subsequent = app.ApplyAsync(app.Settings, draft);
                    break;
                case "duplicate": subsequent = app.TryAutoConnectAsync(); break;
            }
        }
        finally { release.TrySetResult(); }
        await Task.WhenAll(automatic, subsequent).WaitAsync(TimeSpan.FromSeconds(8));
        if (change == "stop") await app.TryAutoConnectAsync();
        var snapshot = app.Session.Snapshot;
        bool correct = change switch
        {
            "pair" => snapshot.State == PlaybackState.Pairing && snapshot.Receiver?.Id == "manual",
            "duplicate" => snapshot.IsActive && snapshot.Receiver?.Id == "candidate",
            _ => snapshot.State == PlaybackState.Idle
        };
        if (!correct || store.Saved.MasterVolume != 37 ||
            store.Saved.LastReceiverId != (change == "duplicate" ? "candidate" : "previous") ||
            change != "duplicate" && engine.Commands.Any(c => c.Text("command") == "start"))
            throw new InvalidOperationException($"Automatic admission after {change}: {snapshot.State}, saved receiver {store.Saved.LastReceiverId}.");
        checks.Add($"Delayed automatic admission after {change} preserves the requested session and saved settings");
    }

    private static async Task VerifySupersededPlayAsync(bool duringCleanup, List<string> checks)
    {
        var dispatcher = Application.Current.Dispatcher;
        var limit = TimeSpan.FromSeconds(6);
        var store = new MemoryStore();
        var current = new Receiver("current", "Current", "192.0.2.1");
        var candidate = new Receiver("candidate", "Candidate", "192.0.2.2");
        var pairing = new Receiver("pairing", "Pairing", "192.0.2.3");
        var discovery = new MockDiscovery { Items = [current, candidate, pairing] };
        var engine = new MockFactory { PeriodicMetrics = false };
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(), engine, dispatcher);
        var catalog = Signal();
        app.CatalogChanged += () => catalog.TrySetResult();
        discovery.Publish();
        await catalog.Task.WaitAsync(limit);
        var entered = Signal();
        var release = Signal();
        if (duringCleanup)
        {
            var started = Signal();
            app.Session.Changed += state => { if (state.State == PlaybackState.Streaming) started.TrySetResult(); };
            await app.ToggleAsync(current);
            await started.Task.WaitAsync(limit);
            await dispatcher.InvokeAsync(() => { }, DispatcherPriority.ApplicationIdle);
            engine.StopEntered = entered;
            engine.StopGate = release;
        }
        else
        {
            store.SaveEntered = entered;
            store.SaveGate = release;
            app.MasterVolume = 37;
        }
        var last = store.Saved.LastReceiverId;
        Task play, pair;
        try
        {
            play = app.ToggleAsync(candidate);
            await entered.Task.WaitAsync(limit);
            pair = app.Session.PairAsync(pairing, app.Settings.Clone(), (_, _) => Task.FromResult<string?>(null));
        }
        finally { release.TrySetResult(); }
        await Task.WhenAll(play, pair).WaitAsync(limit);
        var snapshot = app.Session.Snapshot;
        var stage = duringCleanup ? "cleanup" : "volume save";
        if (snapshot.State != PlaybackState.Pairing || snapshot.Receiver?.Id != pairing.Id
            || store.Saved.LastReceiverId != last || app.Settings.LastReceiverId != last
            || (!duringCleanup && store.Saved.MasterVolume != 37)
            || engine.Commands.Count(c => c.Text("command") == "start") != (duringCleanup ? 1 : 0))
            throw new InvalidOperationException($"Pair during {stage} lost ownership or recorded the rejected Play.");

        await app.StopAsync(userInitiated: false).WaitAsync(limit);
        app.Settings.Options(candidate.Id).AutoConnect = true;
        await app.TryAutoConnectAsync().WaitAsync(limit);
        if (app.Session.Snapshot.Receiver?.Id != candidate.Id || store.Saved.LastReceiverId != candidate.Id)
            throw new InvalidOperationException($"Rejected Play during {stage} consumed the automatic attempt.");
        checks.Add($"Pair during {stage} supersedes Play without consuming its automatic attempt");
    }

    private static async Task VerifyQueuedManualPlayAsync(string edit, List<string> checks)
    {
        var limit = TimeSpan.FromSeconds(6);
        var store = new MemoryStore();
        var settings = store.Load();
        settings.LastReceiverId = "previous";
        var manual = new ManualReceiver("manual", "Speaker", "192.0.2.10", 7100);
        settings.ManualReceivers.Add(manual);
        store.Save(settings);
        var engine = new MockFactory { PeriodicMetrics = false };
        await using var app = new AppViewModel(store, new MockDiscovery { Items = [] }, new MockAutostart(),
            new MockAudio(), engine, Application.Current.Dispatcher);
        var selected = app.AllReceivers.Single();
        var draft = app.Settings.Clone();
        switch (edit)
        {
            case "remove": draft.ManualReceivers.Clear(); break;
            case "address": draft.ManualReceivers[0] = manual with { Host = "192.0.2.20" }; break;
            case "port": draft.ManualReceivers[0] = manual with { Port = 7101 }; break;
            case "hide": draft.Options(manual.Id).Hidden = true; break;
            case "rename": draft.ManualReceivers[0] = manual with { Name = "Renamed" }; break;
        }
        var started = Signal();
        app.Session.Changed += state => { if (state.State == PlaybackState.Streaming) started.TrySetResult(); };
        var entered = store.SaveEntered = Signal();
        var release = store.SaveGate = Signal();
        var apply = app.ApplyAsync(app.Settings, draft);
        Task play;
        bool queued;
        try
        {
            await entered.Task.WaitAsync(limit);
            play = app.ToggleAsync(selected);
            queued = !play.IsCompleted;
        }
        finally { release.TrySetResult(); }
        await apply.WaitAsync(limit);
        var rejected = false;
        try { await play.WaitAsync(limit); }
        catch (InvalidOperationException error) when (error.Message == L.Get("The receiver is unavailable.")) { rejected = true; }
        if (!queued || !store.Saved.ManualReceivers.SequenceEqual(draft.ManualReceivers)
            || store.Saved.ReadOptions(manual.Id).Hidden != (edit == "hide"))
            throw new InvalidOperationException($"Manual Play did not wait for the saved {edit} edit.");
        if (edit != "rename")
        {
            if (!rejected || engine.CreatedCount != 0 || app.Session.Snapshot.State != PlaybackState.Idle
                || app.Settings.LastReceiverId != settings.LastReceiverId || store.Saved.LastReceiverId != settings.LastReceiverId)
                throw new InvalidOperationException($"Queued manual Play survived {edit}: state={app.Session.Snapshot.State}, opens={engine.CreatedCount}, last={store.Saved.LastReceiverId}.");
            checks.Add($"Queued manual Play rejects {edit} without opening an engine or changing the last receiver");
            if (edit is "remove" or "hide") return;
            await app.ToggleAsync(app.AllReceivers.Single()).WaitAsync(limit);
        }
        await started.Task.WaitAsync(limit);
        var current = draft.ManualReceivers.Single();
        var peer = engine.Commands.Single(command => command.Text("command") == "start").GetProperty("params").GetProperty("peers")[0];
        if (engine.CreatedCount != 1 || peer.Text("host") != current.Host || peer.Integer("port") != current.Port
            || app.Session.Snapshot.Receiver?.Name != current.Name || store.Saved.LastReceiverId != current.Id)
            throw new InvalidOperationException($"Manual Play lost the saved route after {edit}.");
        checks.Add($"Manual Play uses the saved name, address and port after {edit}");
    }

    private static TaskCompletionSource Signal() => new(TaskCreationOptions.RunContinuationsAsynchronously);
}
