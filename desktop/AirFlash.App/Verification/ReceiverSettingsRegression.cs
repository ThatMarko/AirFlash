using System.Windows;
using System.Windows.Automation;
using System.Windows.Automation.Peers;
using System.Windows.Automation.Provider;
using System.Windows.Controls;
using System.Windows.Data;
using System.Windows.Threading;
using AirFlash.App.Services;
using AirFlash.App.Ui;
using AirFlash.App.ViewModels;
using AirFlash.Core;
using static AirFlash.App.Verification.UiSmoke;
namespace AirFlash.App.Verification;

internal static class ReceiverSettingsRegression
{
    public static async Task RunAsync(List<string> checks, string directory)
    {
        await CapabilitiesAfterEngineStartupAsync(checks);
        await ProfilesAndLatencyAsync(checks, directory);
        await MultiRoomAsync(checks);
        await MultiRoomRejectionClearsOnRemovalAsync(checks);
        await RemoveManualCleansGroupsAsync(checks);
        await DetachedValidationAsync(checks);
        await ValidationPruningPreservesErrorsAsync(checks);
        await PreLoadedValidationAsync(checks);
        await DisplayNameUpdatesWithoutFocusLossAsync(checks);
        await GeneralOptionsAsync(checks);
        await ResetAsync(checks);
        await ResetFailuresAsync(checks);
    }
    private static void Check(bool condition, string name, List<string> checks)
    { if (!condition) throw new InvalidOperationException(name); checks.Add(name); }
    private static async Task Pump() { await Application.Current.Dispatcher.InvokeAsync(() => { }, DispatcherPriority.ApplicationIdle); await Task.Delay(30); }
    private static async Task Until(Func<bool> condition)
    { using var stop = new CancellationTokenSource(5000); while (!condition()) await Task.Delay(20, stop.Token); }
    private static async Task Drain()
    {
        await Application.Current.Dispatcher.InvokeAsync(() => { }, DispatcherPriority.Loaded);
        await Application.Current.Dispatcher.InvokeAsync(() => { }, DispatcherPriority.ContextIdle);
    }
    private static void Invoke(Button button)
        => ((IInvokeProvider)new ButtonAutomationPeer(button).GetPattern(PatternInterface.Invoke)!).Invoke();
    private static MockDiscovery Discovery() => new() { Items = [new("a", "A", "127.0.0.1") { FollowReceiverClock = true }, new("b", "B", "127.0.0.2")] };
    private static async Task CapabilitiesAfterEngineStartupAsync(List<string> checks)
    {
        await using var engine = new EngineInitialization(_ => Task.FromResult("mock"));
        await using var app = new AppViewModel(new MemoryStore(), Discovery(), new MockAutostart(), new MockAudio(), new MockFactory(), Application.Current.Dispatcher,
            engine, receiverCapabilities: new CapabilityCatalog { Known = true }, isolatedVerification: true);
        app.SetPanelVisible(true); app.Start(); await app.Startup; await Pump();
        var window = new SettingsWindow(app); window.ViewModel.SelectedPage = SettingsViewModel.ReceiversPage; window.Show(); await Pump();
        try
        {
            var refresh = Descendants(window).OfType<Button>().Single(b => ReferenceEquals(b.Command, window.ViewModel.RefreshReceiverProfilesCommand));
            Check(!refresh.IsEnabled, "receiver capability queries wait for engine availability", checks);
            await engine.InitializeAsync(); await Pump();
            Check(refresh.IsEnabled && window.ViewModel.Receivers.All(r => r.Capabilities.Known), "engine readiness enables capability refresh and loads receiver choices", checks);
        }
        finally { window.Close(); }
    }
    private static async Task ProfilesAndLatencyAsync(List<string> checks, string directory)
    {
        var store = new MemoryStore(); var saved = store.Load(); saved.Options("a").Codec = "pcm"; saved.Options("a").SampleRate = "48000"; store.Save(saved);
        var discovery = Discovery(); var catalog = new CapabilityCatalog(); var engine = new MockFactory { AutoReady = false };
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(), engine, Application.Current.Dispatcher, receiverCapabilities: catalog, isolatedVerification: true);
        app.SetPanelVisible(true); app.Start(); await app.Startup; await Pump();
        var window = new SettingsWindow(app); var panel = new ControlPanel(app); window.Show();
        var vm = window.ViewModel;
        try
        {
            vm.SelectedPage = SettingsViewModel.ReceiversPage; await Pump();
            foreach (var expander in Descendants(window).OfType<Expander>()) expander.IsExpanded = true;
            await Pump(); var row = vm.Receivers.Single(r => r.Receiver.Id == "a");
            Check(row.CodecChoices.Count == 1 && row.RateChoices.Count == 1 && row.Options.Codec == "pcm" && row.Options.SampleRate == "48000", "capability refresh and WPF bindings retain unverified explicit profiles", checks);
            catalog.Known = true; vm.RefreshReceiverProfilesCommand.Execute(null); await Until(() => row.Capabilities.Known); await Pump();
            Check(row.CodecChoices.Any(c => Equals(c.Value, "pcm")) && row.TimingChoices.Any(c => Equals(c.Value, "follow")), "receiver choices expose only supported stream combinations", checks);
            row.CodecChoice = row.CodecChoices.Single(c => Equals(c.Value, "auto")); row.RateChoice = row.RateChoices.Single(c => c.Value is null);
            row.TransportChoice = row.TransportChoices.Single(c => Equals(c.Value, "buffered"));
            Check(!row.CodecChoices.Any(c => Equals(c.Value, "pcm")) && !row.TimingChoices.Any(c => Equals(c.Value, "ntp")), "buffered transport removes PCM and NTP from selectable options", checks);
            row.TransportChoice = row.TransportChoices.Single(c => Equals(c.Value, "auto"));
            row.Options.LatencyMode = "custom"; row.Options.CustomBufferMs = 650;
            Check(await vm.ApplyAsync(), "automatic receiver profile and custom latency persist", checks);
            Check(app.CanEditGlobalLatency, "idle panel permits editing the global default", checks);
            await app.ToggleAsync(app.AllReceivers.Single(r => r.Id == "a")); await Until(() => engine.EmitEvent is not null); await Pump();
            Check(app.Snapshot.State == PlaybackState.Connecting && !app.CanEditGlobalLatency, "connecting independent receiver latency disables the global default", checks);
            engine.EmitEvent!(new { @event = "streaming" });
            await Until(() => app.Snapshot.State == PlaybackState.Streaming); await Pump(); panel.ShowPanel(); await Pump();
            var latency = Descendants(panel).OfType<ComboBox>().Single(c => System.Windows.Automation.AutomationProperties.GetName(c) == L.Get("Global latency mode"));
            Check(!app.CanEditGlobalLatency && !latency.IsEnabled && app.GlobalLatencyHint.Length > 0, "playing independent receiver latency disables global dropdown and explains where to adjust it", checks);
            var latencySettingsButton = Descendants(panel).OfType<Button>().Single(b => System.Windows.Automation.AutomationProperties.GetName(b) == L.Get("Latency settings"));
            var latencyPage = -1;
            void OnLatencySettings(int page) => latencyPage = page;
            panel.LatencySettingsRequested += OnLatencySettings;
            latencySettingsButton.RaiseEvent(new RoutedEventArgs(Button.ClickEvent)); await Pump();
            panel.LatencySettingsRequested -= OnLatencySettings;
            Check(latencyPage == SettingsViewModel.ReceiversPage, "disabled global latency routes its settings button to receiver latency", checks);
            var global = app.LatencyMode; app.LatencyMode = "buffered";
            Check(app.LatencyMode == global && store.Saved.LatencyMode == global, "disabled global latency rejects writes", checks);
            Check(row.CodecChoices[0].Label == L.Format("Automatic ({0})", "ALAC") && row.TimingChoices[0].Label == L.Format("Automatic ({0})", L.Get("Follow receiver PTP clock")), "automatic labels show negotiated codec and receiver clock role", checks);
            var profileSelectors = Descendants(window).OfType<ComboBox>().Where(c => ReferenceEquals(c.DataContext, row)
                && System.Windows.Data.BindingOperations.GetBinding(c, System.Windows.Controls.Primitives.Selector.SelectedItemProperty) is not null).ToArray();
            Check(profileSelectors.Length == 4 && profileSelectors.All(c => c.SelectedItem is StreamChoice), "WPF profile selectors display their current selections after linked options and labels change", checks);
            Descendants(window).OfType<Expander>().First(e => ReferenceEquals(e.DataContext, row) && (string?)e.Header == L.Get("Advanced settings")).BringIntoView(); await Pump();
            Render(window, Path.Combine(directory, "receiver-stream-profiles.png"), 1); Render(panel, Path.Combine(directory, "receiver-latency-disabled.png"), 1);
            Check(profileSelectors.All(c => c.SelectedItem is StreamChoice selected && Descendants(c).OfType<TextBlock>().Any(t => t.Text == selected.Label)),
                "current receiver choices render their automatic labels in the collapsed dropdowns", checks);
            engine.EmitEvent!(new { @event = "standby", reason = "silence" }); await Until(() => app.Snapshot.State == PlaybackState.Standby); await Pump();
            Check(!app.CanEditGlobalLatency && !latency.IsEnabled, "standby retains the current receiver latency override", checks);
            engine.EmitEvent!(new { @event = "resuming" }); engine.EmitEvent!(new { @event = "streaming" });
            await Until(() => app.Snapshot.State == PlaybackState.Streaming);
            row.Options.Codec = "pcm"; await Pump();
            Check(row.TransportChoices[0].Label == L.Format("Automatic (expected: {0})", L.Get("Real-time UDP")), "unapplied stream edits display predictions instead of active-session values", checks);
            row.Options.Codec = "auto"; row.Options.LatencyMode = null; row.Options.CustomBufferMs = null;
            engine.AutoReady = true;
            Check(await vm.ApplyAsync(), "receiver latency can return to the global default", checks);
            await Until(() => app.Snapshot.State == PlaybackState.Streaming && app.CanEditGlobalLatency); await Pump(); Check(latency.IsEnabled, "returning to inheritance immediately enables the global dropdown", checks);
            await app.StopAsync(); await Pump();
            await app.ToggleAsync(app.AllReceivers.Single(r => r.Id == "b")); await Until(() => app.Snapshot.State == PlaybackState.Streaming); await Pump();
            Check(app.CanEditGlobalLatency && latency.IsEnabled, "switching to an inheriting target enables the global latency control", checks);
            await app.StopAsync(); await Pump();
            vm.Draft.SoftwareGroups.Add(new() { Id = "software:verification", Name = "G", LeftId = "a", RightId = "b" }); vm.Draft.Options("b").LatencyMode = "buffered";
            Check(await vm.ApplyAsync(), "software group and independent member latency persist", checks);
            await Pump();
            var groupSelector = Descendants(window).OfType<ComboBox>().Single(c => c.DataContext is SoftwareGroupEditor && System.Windows.Data.BindingOperations.GetBinding(c, System.Windows.Controls.Primitives.Selector.SelectedItemProperty) is not null);
            Check(groupSelector.SelectedItem is StreamChoice groupRate && Descendants(groupSelector).OfType<TextBlock>().Any(t => t.Text == groupRate.Label), "software group sample rate remains selected and visibly rendered", checks);
            await app.ToggleAsync(app.AllReceivers.Single(r => r.IsSoftwareGroup)); await Until(() => app.Snapshot.State == PlaybackState.Streaming); await Pump();
            Check(!app.CanEditGlobalLatency && !row.CanSetSampleRate, "software member latency disables global control and group owns member sample rate", checks);
            await app.StopAsync(); await Pump(); Check(app.CanEditGlobalLatency && latency.IsEnabled, "stopping a software group restores global latency editing", checks);
        }
        finally { window.Close(); panel.ShutdownPanel(); }
    }
    private static async Task MultiRoomAsync(List<string> checks)
    {
        var store = new MemoryStore();
        var discovery = new MockDiscovery { Items = [new("a", "A", "127.0.0.1"), new("b", "B", "127.0.0.2"), new("c", "C", "127.0.0.3")] };
        var engine = new MockFactory();
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(), engine, Application.Current.Dispatcher, isolatedVerification: true);
        app.SetPanelVisible(true); app.Start(); await app.Startup; await Pump();
        var window = new SettingsWindow(app); window.ViewModel.SelectedPage = SettingsViewModel.ReceiversPage; window.Show(); await Pump();
        var vm = window.ViewModel;
        try
        {
            vm.AddMultiRoomGroupCommand.Execute(null); await Pump();
            var editor = vm.Groups.Single(); editor.AddMemberCommand.Execute(null); await Pump();
            Check(editor.Members.Count == 3, "multi-room editor adds a third speaker", checks);
            editor.Members[2].OffsetMs = 40;
            Check(await vm.ApplyAsync(), "multi-room group and member offsets persist", checks);
            await Pump();
            var removeButton = Descendants(window).OfType<Button>().Single(b => ReferenceEquals(b.Command, editor.Members[2].RemoveCommand));
            Check(removeButton.IsEnabled, "multi-room member controls become editable after saving", checks);
            editor.Members[2].OffsetMs = -25;
            Check(await vm.ApplyAsync() && store.Saved.SoftwareGroups.Single().Members[2].OffsetMs == -25, "multi-room offsets remain editable after the first save", checks);
            await Pump();
            editor.Members[2].RemoveCommand.Execute(null);
            Check(editor.Members.Count == 2 && editor.Members.All(row => !row.RemoveCommand.CanExecute(null)), "multi-room removal retains at least two speakers", checks);
            editor.AddMemberCommand.Execute(null);
            Check(await vm.ApplyAsync(), "multi-room membership remains editable after saving", checks);
            await app.ToggleAsync(app.AllReceivers.Single(r => r.IsSoftwareGroup)); await Until(() => app.Snapshot.State == PlaybackState.Streaming);
            var start = engine.Commands.Last(c => c.Text("command") == "start").GetProperty("params");
            Check(start.Text("group_mode") == "multi_room" && start.GetProperty("peers").GetArrayLength() == 3, "multi-room playback starts every saved speaker", checks);
            await app.StopAsync();
        }
        finally { window.Close(); }
    }
    private static async Task MultiRoomRejectionClearsOnRemovalAsync(List<string> checks)
    {
        var store = new MemoryStore();
        const ulong airPlay2 = 1UL << 40;
        var discovery = new MockDiscovery
        {
            Items =
            [
                new("a", "A", "127.0.0.1") { Features = airPlay2, SourceVersion = "354.54.6" },
                new("b", "B", "127.0.0.2") { Features = airPlay2, SourceVersion = "354.54.6" },
                new("c", "C", "127.0.0.3") { Features = airPlay2, SourceVersion = "354.54.6" },
                new("classic", "Classic", "127.0.0.4") { Features = 0, SourceVersion = "354.54.6" }
            ]
        };
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(), new MockFactory(), Application.Current.Dispatcher, isolatedVerification: true);
        app.SetPanelVisible(true); app.Start(); await app.Startup; await Pump();
        var window = new SettingsWindow(app); window.ViewModel.SelectedPage = SettingsViewModel.ReceiversPage; window.Show(); await Pump();
        var vm = window.ViewModel;
        try
        {
            vm.Draft.SoftwareGroups.Add(new()
            {
                Id = "software:rejection", Name = "Group", GroupMode = "multi_room", LeftId = "a", RightId = "b",
                Members =
                [
                    new GroupMemberConfig { ReceiverId = "a", OffsetMs = 0 },
                    new GroupMemberConfig { ReceiverId = "b", OffsetMs = 0 },
                    new GroupMemberConfig { ReceiverId = "c", OffsetMs = 0 }
                ]
            });
            await Pump();
            var editor = vm.Groups.Single();
            Check(editor.Members.Count == 3, "multi-room rejection fixture has three members", checks);
            editor.Members[2].ReceiverId = "classic"; await Pump();
            Check(editor.MembershipError == MixedGroupMessage.Action && editor.Members[2].ReceiverId == "c"
                && editor.Group.Members[2].ReceiverId == "c" && !editor.HasMembershipConflict,
                "mixed classic member selection is rejected with the localized message and unchanged membership", checks);
            editor.Members[2].RemoveCommand.Execute(null); await Pump();
            Check(editor.Members.Count == 2 && editor.MembershipError.Length == 0 && !editor.HasMembershipConflict,
                "removing a member clears the stale rejection message after membership becomes valid", checks);
            Check(await vm.ApplyAsync() && store.Saved.SoftwareGroups.Single().Members.Count == 2,
                "valid multi-room group applies after clearing the rejection message", checks);
        }
        finally { window.Close(); }
    }
    private static async Task RemoveManualCleansGroupsAsync(List<string> checks)
    {
        var store = new MemoryStore();
        var discovery = new MockDiscovery { Items = [new("a", "A", "127.0.0.1"), new("b", "B", "127.0.0.2"), new("c", "C", "127.0.0.3")] };
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(), new MockFactory(), Application.Current.Dispatcher, isolatedVerification: true);
        app.SetPanelVisible(true); app.Start(); await app.Startup; await Pump();
        var window = new SettingsWindow(app); window.ViewModel.SelectedPage = SettingsViewModel.ReceiversPage; window.Show(); await Pump();
        var vm = window.ViewModel;
        try
        {
            vm.AddManual("Manual", "127.0.0.9", 7000); await Pump();
            var manualId = vm.Receivers.Single(r => r.Receiver.IsManual).Receiver.Id;
            Check(vm.GroupCandidates.Any(r => r.Id == manualId) && vm.MultiRoomCandidates.Any(r => r.Id == manualId),
                "manual receiver joins both group candidate lists", checks);
            vm.Draft.SoftwareGroups.Add(new() { Id = "software:remove-stereo", Name = "Stereo", LeftId = manualId, RightId = "a" });
            vm.Draft.SoftwareGroups.Add(new()
            {
                Id = "software:remove-pair", Name = "Pair", GroupMode = "multi_room", LeftId = manualId, RightId = "b",
                Members = [new GroupMemberConfig { ReceiverId = manualId, OffsetMs = 0 }, new GroupMemberConfig { ReceiverId = "b", OffsetMs = 10 }]
            });
            vm.Draft.SoftwareGroups.Add(new()
            {
                Id = "software:remove-trim", Name = "Trim", GroupMode = "multi_room", LeftId = manualId, RightId = "a",
                Members =
                [
                    new GroupMemberConfig { ReceiverId = manualId, OffsetMs = 0 },
                    new GroupMemberConfig { ReceiverId = "a", OffsetMs = 15 },
                    new GroupMemberConfig { ReceiverId = "c", OffsetMs = -5 }
                ]
            });
            await Pump();
            Check(vm.Groups.Count == 3, "remove-manual fixture exposes stereo and multi-room groups", checks);
            vm.Receivers.Single(r => r.Receiver.Id == manualId).RemoveCommand.Execute(null); await Pump();
            Check(!vm.Draft.ManualReceivers.Any(r => r.Id == manualId) && vm.Receivers.All(r => r.Receiver.Id != manualId),
                "manual receiver removal deletes the record and receiver row", checks);
            Check(vm.GroupCandidates.All(r => r.Id != manualId) && vm.MultiRoomCandidates.All(r => r.Id != manualId),
                "manual receiver removal drops it from group candidates", checks);
            Check(vm.Draft.SoftwareGroups.All(g => g.Id is not ("software:remove-stereo" or "software:remove-pair"))
                && vm.Draft.SoftwareGroups.Single().Id == "software:remove-trim"
                && vm.Draft.SoftwareGroups.Single().Members.Select(m => m.ReceiverId).SequenceEqual(["a", "c"])
                && vm.Draft.SoftwareGroups.Single().Members.Select(m => m.OffsetMs).SequenceEqual([15, -5]),
                "removing a manual receiver splits stereo and two-member groups and trims multi-room members", checks);
            Check(vm.Draft.Validate() is null && vm.HasChanges && vm.ApplyCommand.CanExecute(null),
                "repaired draft after manual removal is valid and ready to apply", checks);
            Check(await vm.ApplyAsync() && store.Saved.Validate() is null && store.Saved.ManualReceivers.Count == 0
                && store.Saved.SoftwareGroups.All(g => g.MemberIds.All(id => id != manualId)),
                "repaired group membership persists without the removed manual receiver", checks);
        }
        finally { window.Close(); }
    }
    private static async Task DetachedValidationAsync(List<string> checks)
    {
        var store = new MemoryStore();
        var discovery = new MockDiscovery { Items = [new("a", "A", "127.0.0.1")] };
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(), new MockFactory(), Application.Current.Dispatcher, isolatedVerification: true);
        app.SetPanelVisible(true); app.Start(); await app.Startup; await Pump();
        var window = new SettingsWindow(app); window.ViewModel.SelectedPage = 0; window.Show(); await Pump();
        var vm = window.ViewModel;
        try
        {
            var retries = Descendants(window).OfType<TextBox>().Single(box => AutomationProperties.GetName(box) == L.Get("Maximum retry attempts"));
            retries.Text = "invalid"; await Drain();
            Check(!vm.ApplyCommand.CanExecute(null) && !vm.OkCommand.CanExecute(null),
                "invalid General-page numeric text blocks Apply and OK", checks);
            vm.SelectedPage = SettingsViewModel.ReceiversPage; await Drain();
            Check(!vm.ApplyCommand.CanExecute(null) && !vm.OkCommand.CanExecute(null) && vm.Error.Length > 0,
                "hidden cached page keeps blocking Apply and OK after page switch", checks);
            vm.SelectedPage = 0; await Drain();
            retries.Text = "5"; await Drain();
            Check(vm.OkCommand.CanExecute(null) && vm.Error.Length == 0,
                "correcting hidden page text clears its validation error", checks);

            vm.AddManual("Manual", "127.0.0.9", 7000); await Pump();
            vm.SelectedPage = SettingsViewModel.ReceiversPage; await Pump();
            var manual = vm.Receivers.Single(r => r.Receiver.IsManual);
            var manualExpander = Descendants(window).OfType<Expander>().Single(expander => ReferenceEquals(expander.DataContext, manual));
            manualExpander.IsExpanded = true; await Pump();
            var custom = Descendants(window).OfType<TextBox>().Single(box =>
                ReferenceEquals(box.DataContext, manual)
                && BindingOperations.GetBinding(box, TextBox.TextProperty)?.Path?.Path?.EndsWith("Options.CustomBufferMs", StringComparison.Ordinal) == true);
            vm.Draft.MasterVolume = 90;
            custom.Text = "invalid"; await Pump();
            Check(!vm.ApplyCommand.CanExecute(null) && !vm.OkCommand.CanExecute(null) && vm.Error.Length > 0,
                "invalid manual receiver numeric text blocks Apply and OK", checks);
            manual.RemoveCommand.Execute(null);
            await Drain();
            Check(vm.Receivers.All(r => !r.Receiver.IsManual) && vm.Error.Length == 0
                && vm.ApplyCommand.CanExecute(null) && vm.OkCommand.CanExecute(null),
                "removing the invalid manual row prunes detached validation without dropping valid pending edits", checks);
            Check(await vm.ApplyAsync() && store.Saved.MasterVolume == 90,
                "apply succeeds once detached validation errors are pruned", checks);
        }
        finally { window.Close(); }
    }
    private static async Task ValidationPruningPreservesErrorsAsync(List<string> checks)
    {
        var store = new MemoryStore();
        var discovery = new MockDiscovery { Items = [new("a", "A", "127.0.0.1")] };
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(), new MockFactory(), Application.Current.Dispatcher, isolatedVerification: true);
        app.SetPanelVisible(true); app.Start(); await app.Startup; await Pump();
        var window = new SettingsWindow(app); window.ViewModel.SelectedPage = 0; window.Show(); await Pump();
        var vm = window.ViewModel;
        try
        {
            vm.Draft.MasterVolume = 77;
            store.Fail = true;
            Check(!await vm.ApplyAsync() && vm.Error.Length > 0,
                "failed apply exposes a non-validation error", checks);
            var error = vm.Error;
            store.Fail = false;
            vm.SelectedPage = SettingsViewModel.AboutPage; await Drain();
            Check(vm.Error == error && Descendants(window).OfType<TextBlock>().Any(text => text.Text == error),
                "switching pages preserves a non-validation apply error during validation pruning", checks);
        }
        finally { window.Close(); }
    }
    private sealed class LogicalOnlyHost : FrameworkElement
    {
        public void AddLogical(UIElement child) => AddLogicalChild(child);
    }
    private static async Task PreLoadedValidationAsync(List<string> checks)
    {
        var store = new MemoryStore();
        var discovery = new MockDiscovery { Items = [new("a", "A", "127.0.0.1")] };
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(), new MockFactory(), Application.Current.Dispatcher, isolatedVerification: true);
        app.SetPanelVisible(true); app.Start(); await app.Startup; await Pump();
        // Let inherited DataContext and the template's initial transfer settle
        // while the window is still detached from a presentation source.
        // Otherwise that transfer can overwrite the simulated edit.
        var window = new SettingsWindow(app);
        var vm = window.ViewModel;
        try
        {
            vm.Draft.MasterVolume = 77;
            vm.Draft.LatencyMode = "custom";
            vm.SelectedPage = SettingsViewModel.StreamingPage;
            await Drain();
            var latency = Descendants(window.PageContainer).OfType<TextBox>().Single(box => AutomationProperties.GetName(box) == L.Get("Custom latency"));
            Check(!latency.IsLoaded, "freshly added page control is validated before Loaded", checks);
            var latencyBinding = BindingOperations.GetBindingExpression(latency, TextBox.TextProperty);
            Check(latency.IsEnabled && latencyBinding?.Status == BindingStatus.Active && ReferenceEquals(latencyBinding.DataItem, vm)
                && latency.Text == vm.Draft.CustomBufferMs.ToString(),
                "the production latency binding has transferred its initial value before Loaded", checks);
            Check(vm.OkCommand.CanExecute(null) && vm.ApplyCommand.CanExecute(null),
                "valid custom latency allows both commands before the edit", checks);
            var logicalHost = new LogicalOnlyHost();
            var logicalTarget = new TextBox();
            logicalHost.AddLogical(logicalTarget);
            window.PageContainer.Children.Add(logicalHost);
            try
            {
                Check(!Descendants(window.PageContainer).Contains(logicalTarget),
                    "logical-only validation target is not a visual descendant", checks);
                Check(window.IsAttachedValidationTarget(logicalTarget),
                    "logical-tree attachment retains a validation target before visual attachment", checks);
            }
            finally { window.PageContainer.Children.Remove(logicalHost); }
            var initial = vm.Draft.CustomBufferMs;
            latency.Text = "invalid"; await Drain();
            var okEnabled = vm.OkCommand.CanExecute(null);
            Check(!latency.IsLoaded && Validation.GetHasError(latency) && vm.Draft.CustomBufferMs == initial
                && !okEnabled && !vm.ApplyCommand.CanExecute(null) && vm.Error == L.Get("Correct the highlighted fields before applying."),
                $"validation errors raised before Loaded remain tracked and block OK (ok={okEnabled}, error={vm.Error}, text={latency.Text})", checks);
            window.Show(); await Drain();
            Check(latency.IsLoaded && Validation.GetHasError(latency) && !vm.ApplyCommand.CanExecute(null)
                && !vm.OkCommand.CanExecute(null) && latency.Text == "invalid",
                "pre-loaded validation errors still block Apply and OK after layout", checks);
            latency.Text = "5"; await Drain();
            Check(!Validation.GetHasError(latency) && vm.Draft.CustomBufferMs == 5
                && vm.OkCommand.CanExecute(null) && vm.ApplyCommand.CanExecute(null) && vm.Error.Length == 0,
                "correcting a pre-loaded validation error clears its tracking after Loaded", checks);
        }
        finally { window.Close(); }
    }
    private static async Task DisplayNameUpdatesWithoutFocusLossAsync(List<string> checks)
    {
        var store = new MemoryStore();
        var discovery = new MockDiscovery { Items = [new("a", "A", "127.0.0.1")] };
        await using var app = new AppViewModel(store, discovery, new MockAutostart(), new MockAudio(), new MockFactory(), Application.Current.Dispatcher, isolatedVerification: true);
        app.SetPanelVisible(true); app.Start(); await app.Startup; await Pump();
        var window = new SettingsWindow(app); window.ViewModel.SelectedPage = SettingsViewModel.ReceiversPage; window.Show(); window.Activate(); await Pump();
        var vm = window.ViewModel;
        try
        {
            var row = vm.Receivers.Single(r => r.Receiver.Id == "a");
            var textBox = Descendants(window).OfType<TextBox>().Single(box =>
                ReferenceEquals(box.DataContext, row)
                && BindingOperations.GetBinding(box, TextBox.TextProperty)?.Path?.Path == "Options.DisplayName");
            textBox.BringIntoView(); await Pump();
            Check(textBox.Focus() && textBox.IsKeyboardFocused, "display-name editor receives keyboard focus", checks);
            var ok = (Button)window.FindName("OkButton");
            textBox.Text = "Studio";
            await Pump();
            Check(textBox.IsKeyboardFocused && row.Options.DisplayName == "Studio" && vm.HasChanges && ok.IsEnabled,
                "display-name edits reach the receiver options and enable OK before focus leaves", checks);
            Invoke(ok);
            await Until(() => store.Saved.ReadOptions("a").DisplayName == "Studio" && !vm.HasChanges);
            Check(app.Settings.ReadOptions("a").DisplayName == "Studio" && store.Saved.ReadOptions("a").DisplayName == "Studio",
                "default OK persists the display name edited without losing focus", checks);
        }
        finally { window.Close(); }
    }
    private static async Task GeneralOptionsAsync(List<string> checks)
    {
        var store = new MemoryStore();
        await using var app = new AppViewModel(store, Discovery(), new MockAutostart(), new MockAudio(), new MockFactory(), Application.Current.Dispatcher, isolatedVerification: true);
        app.SetPanelVisible(true); app.Start(); await app.Startup; await Pump();
        var window = new SettingsWindow(app); window.ViewModel.SelectedPage = 0; window.Show(); await Pump();
        var vm = window.ViewModel;
        ControlPanel? panel = null;
        try
        {
            var masterCheck = Descendants(window).OfType<CheckBox>().Single(box => AutomationProperties.GetName(box) == L.Get("Show master volume"));
            var softwareCheck = Descendants(window).OfType<CheckBox>().Single(box => AutomationProperties.GetName(box) == L.Get("Use software rendering"));
            Check(masterCheck.Content as string == L.Get("Show master volume") && masterCheck.IsChecked == true && vm.Draft.ShowMasterControl,
                "General page exposes the Show master volume checkbox with its saved default", checks);
            Check(softwareCheck.Content as string == L.Get("Use software rendering") && softwareCheck.IsChecked == false && !vm.Draft.UseSoftwareRendering,
                "General page exposes the software rendering checkbox with its opt-in default", checks);
            Check(Descendants(window).OfType<TextBlock>().Any(text => text.Text == L.Get("Uses software rendering to avoid some GPU overlay tools. Takes effect after restarting AirFlash.")),
                "General page explains the software rendering restart requirement", checks);
            masterCheck.IsChecked = false;
            softwareCheck.IsChecked = true;
            vm.Draft.MasterVolume = 70;
            await Pump();
            Check(!vm.Draft.ShowMasterControl && vm.Draft.UseSoftwareRendering && vm.ApplyCommand.CanExecute(null),
                "General page toggles update the draft and enable Apply", checks);
            Check(await vm.ApplyAsync() && !app.Settings.ShowMasterControl && app.Settings.UseSoftwareRendering
                && !store.Saved.ShowMasterControl && store.Saved.UseSoftwareRendering && store.Saved.MasterVolume == 70,
                "General page checkboxes persist show-master-volume and software-rendering settings", checks);
            panel = new ControlPanel(app); panel.ShowPanel(); await Pump();
            var label = (TextBlock)panel.FindName("MasterVolumeLabel");
            Check(!label.IsVisible && app.Settings.MasterVolume == 70,
                "hidden master control does not alter the master volume setting", checks);
            softwareCheck.IsChecked = false; await Pump();
            vm.CancelCommand.Execute(null); await Pump();
            Check(app.Settings.UseSoftwareRendering && store.Saved.UseSoftwareRendering,
                "cancelling an unapplied software-rendering change retains the saved setting", checks);
            var reopened = new SettingsWindow(app); reopened.ViewModel.SelectedPage = 0; reopened.Show(); await Pump();
            try
            {
                var reloaded = Descendants(reopened).OfType<CheckBox>().Single(box => AutomationProperties.GetName(box) == L.Get("Use software rendering"));
                Check(reloaded.IsChecked == true, "reopened settings show the saved software-rendering preference", checks);
            }
            finally { reopened.Close(); }
        }
        finally { panel?.ShutdownPanel(); window.Close(); }
    }
    private static async Task ResetAsync(List<string> checks)
    {
        var store = new MemoryStore(); var discovery = Discovery(); var audio = new MockAudio(); var startup = new MockAutostart(); var restart = new RestartProbe();
        await using var app = new AppViewModel(store, discovery, startup, audio, new MockFactory(), Application.Current.Dispatcher, restart: restart, isolatedVerification: true);
        app.SetPanelVisible(true); app.Start(); await app.Startup; await Pump(); await app.ToggleAsync(app.AllReceivers.Single(r => r.Id == "a")); await Until(() => app.Snapshot.State == PlaybackState.Streaming);
        var window = new SettingsWindow(app); window.Show(); var vm = window.ViewModel;
        try
        {
            vm.Draft.Theme = "dark"; vm.ConfirmReset = () => false; await vm.ResetAsync();
            Check(store.Resets == 0 && restart.Calls == 0 && app.Snapshot.IsActive, "cancelling reset retains playback, settings and draft", checks);
            store.SaveEntered = new(TaskCreationOptions.RunContinuationsAsynchronously); store.SaveGate = new(TaskCreationOptions.RunContinuationsAsynchronously);
            app.MasterVolume = 56; var flush = app.FlushVolumeAsync(); await store.SaveEntered.Task;
            vm.ConfirmReset = () => true; var resetting = vm.ResetAsync(); await Pump();
            Check(!resetting.IsCompleted && store.Resets == 0 && vm.IsApplying, "reset waits for already-started settings persistence", checks);
            store.SaveGate.TrySetResult(); await flush; await resetting;
            Check(store.Resets == 1 && restart.Calls == 1 && !app.Session.Snapshot.IsActive && !discovery.Running && !startup.Enabled && audio.Restores > 0, "reset stops streaming and discovery, restores audio, removes data and schedules one restart", checks);
            Check(store.Saved.MasterVolume == 100 && store.Saved.Theme == "system", "reset discards pending volume and unsaved appearance", checks);
            var saves = store.Saves; await app.FlushVolumeAsync(); await app.DisposeAsync();
            Check(store.Saves == saves, "shutdown after reset never saves the old configuration", checks);
        }
        finally { store.SaveGate?.TrySetResult(); window.Close(); }
    }
    private static async Task ResetFailuresAsync(List<string> checks)
    {
        var store = new MemoryStore { FailReset = true }; var saved = store.Load(); saved.StartAtLogin = true; store.Save(saved);
        var startup = new MockAutostart(); var restart = new RestartProbe();
        await using var app = new AppViewModel(store, Discovery(), startup, new MockAudio(), new MockFactory(), Application.Current.Dispatcher, restart: restart, isolatedVerification: true);
        app.SetPanelVisible(true); app.Start(); await app.Startup; await Pump();
        using var vm = new SettingsViewModel(app) { ConfirmReset = () => true };
        await vm.ResetAsync();
        Check(vm.Error.Length > 0 && vm.CanEdit && !app.IsClosing && restart.Calls == 0 && startup.Enabled, "reset deletion failure is visible and restores startup settings", checks);
        store.FailReset = false; restart.Fail = true; await vm.ResetAsync();
        Check(vm.Error.Length > 0 && vm.CanEdit && !app.IsClosing && app.Settings.MasterVolume == 100, "restart failure leaves defaults and usable settings with a visible error", checks);
        restart.Fail = false; await vm.ResetAsync();
        Check(app.IsClosing && restart.Calls == 2, "failed reset can be retried without restarting twice", checks);
    }
    private sealed class RestartProbe : IRestartService
    {
        public int Calls; public bool Fail;
        public void Schedule() { Calls++; if (Fail) throw new IOException("mock restart failed"); }
    }
    private sealed class CapabilityCatalog : IReceiverCapabilityCatalog
    {
        public bool Known;
        public Task<ReceiverCapabilitySet> QueryAsync(Receiver receiver, CancellationToken cancellation = default)
        {
            if (!Known) return Task.FromResult(ReceiverCapabilitySet.Unknown);
            var members = receiver.Peers.Select(peer =>
            {
                var profiles = new List<ReceiverProfile>();
                foreach (var rate in new[] { 44100, 48000 })
                    foreach (var codec in new[] { "auto", "pcm", "alac" })
                        foreach (var transport in new[] { "auto", "realtime", "buffered" })
                            foreach (var timing in new[] { "auto", "ptp", "ntp", "follow" })
                                if (!(transport == "buffered" && (codec == "pcm" || timing == "ntp")) && (timing != "follow" || peer.FollowReceiverClock))
                                    profiles.Add(new(codec, transport, timing, rate, codec == "pcm" ? "pcm" : "alac", transport == "buffered" ? "buffered" : "realtime", timing == "ntp" ? "ntp" : timing == "follow" || timing == "auto" && peer.FollowReceiverClock ? "follow" : "ptp"));
                return new ReceiverCapabilities(peer.Id, peer.Address, peer.Port, true, profiles.ToArray());
            }).ToArray();
            return Task.FromResult(new ReceiverCapabilitySet(members));
        }
    }
}

