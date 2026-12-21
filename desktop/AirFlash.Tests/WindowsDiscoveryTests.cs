using System.ComponentModel;
using AirFlash.App.Services;
using AirFlash.Core;
using Xunit;
namespace AirFlash.Tests;

// Scoped discovery uses the same coordinator as deadline/cancellation fixtures.
// Settlement in this fake is an explicit guarantee, never an OS observation.
public sealed class WindowsDiscoveryTests
{
    private const string Type = "_airplay._tcp.local", Name = "Office._airplay._tcp.local";
    private const string UnicodeName = "Гостиная._airplay._tcp.local";
    private static ServiceRecord Record(string address = "192.0.2.10") => new(Name, Type, address, 7000,
        new Dictionary<string, string> { ["deviceid"] = "synthetic-device" });
    private static ServiceRecord RecordFor(string name, string address = "192.0.2.10", string deviceId = "synthetic-device", string gpn = "Room") =>
        new(name, Type, address, 7000, new Dictionary<string, string> { ["deviceid"] = deviceId, ["gpn"] = gpn });
    [Fact]
    public void MissingDnsEntryPointsReportsFailureWithoutOpeningQueries()
    {
        var api = new FakeDns(); using var discovery = Create(api, dnsAvailable: () => false);
        string? failure = null; discovery.Failed += value => failure = value;
        discovery.Start(); Assert.NotNull(failure); Assert.Empty(api.Operations);
        Assert.Equal(0, discovery.Snapshot.ActiveQueries);
    }
    [Fact]
    public void CallbackErrorStatusIsReportedWithoutPublishingInvalidResults()
    {
        var api = new FakeDns(); using var discovery = Create(api);
        var failures = 0; discovery.Failed += _ => failures++;
        discovery.Start(); api.Browsers[0].Announce(5);
        api.Browsers[1].Announce(0, new DnsAnnouncement(WindowsDiscoveryTests.Name, 120)); api.Resolvers[0].Resolve(5, null);
        Assert.Equal(2, failures); Assert.Equal(0, discovery.Snapshot.CachedRecords);
    }
    [Fact]
    public void DisposeBeforeStartDoesNotPublishRunningState()
    {
        var api = new FakeDns();
        using var discovery = Create(api);
        var running = new List<bool>();
        discovery.RunningChanged += running.Add;
        discovery.Dispose();
        Assert.Empty(running);
        Assert.Empty(api.Operations);
    }

    [Fact]
    public void UnavailableDnsReportsStoppedWithoutStartingQueries()
    {
        var api = new FakeDns();
        using var discovery = new WindowsDiscovery(api, TimeProvider.System, () => [], _ => { }, dnsAvailable: () => false);
        var running = new List<bool>();
        discovery.RunningChanged += running.Add;
        discovery.Start();
        Assert.Equal(new[] { false }, running);
        Assert.Empty(api.Operations);
    }

    [Fact]
    public void FailedBrowsersReportPausedAndHiddenInterfaceChangesNeverStartQueries()
    {
        var api = new FakeDns { FailBrowse = true }; using var discovery = Create(api);
        var running = new List<bool>(); var failures = 0;
        discovery.RunningChanged += running.Add; discovery.Failed += _ => failures++;
        discovery.Start(); Assert.Equal(new[] { false }, running); Assert.Equal(2, failures);
        discovery.Stop(); api.FailBrowse = false; discovery.SetInterface("missing"); Assert.Equal(2, api.Operations.Count);
        discovery.SetInterface(""); discovery.Start(); Assert.Equal(4, api.Browsers.Count); Assert.True(running[^1]);
    }
    [Fact]
    public void RepeatedBrowseKeepsOneResolveAndLateRetiredResultsAreRejected()
    {
        var api = new FakeDns(); using var discovery = Create(api);
        IReadOnlyList<Receiver> last = []; discovery.Changed += items => last = items;
        discovery.Start(); discovery.Start(); Assert.Equal(2, api.Browsers.Count);
        for (var i = 0; i < 100; i++) api.Browsers[0].Announce(0, new DnsAnnouncement(WindowsDiscoveryTests.Name, 120));
        Assert.Single(api.Resolvers);
        api.Resolvers[0].Resolve(0, Record()); api.Resolvers[0].Resolve(0, Record("192.0.2.11"));
        Assert.Equal("192.0.2.10", Assert.Single(last).Address); Assert.Equal(1, api.Resolvers[0].Stops);
        var changes = 0; discovery.Changed += _ => changes++;
        discovery.Stop(); discovery.Stop(); Assert.Equal(0, changes);
        Assert.All(api.Operations, operation => Assert.Equal(1, operation.Stops));
        api.Resolvers[0].Resolve(0, Record("192.0.2.99")); Assert.Equal(0, changes);
        discovery.Start(); api.Browsers[2].Announce(0, new DnsAnnouncement(WindowsDiscoveryTests.Name, 120)); api.Resolvers[1].Resolve(0, Record()); Assert.Single(last);
    }
    [Fact]
    public void RemovalCancelsOutsideCacheLockAndRejectsLateResults()
    {
        var api = new FakeDns(); using var discovery = Create(api);
        IReadOnlyList<Receiver> last = []; discovery.Changed += items => last = items;
        discovery.Start(); api.Browsers[0].Announce(0, new DnsAnnouncement(WindowsDiscoveryTests.Name, 120)); api.Resolvers[0].Resolve(0, Record());
        api.Resolvers[0].DuringStop = () => Assert.True(Task.Run(() => api.Resolvers[0].Resolve(0, Record())).Wait(TimeSpan.FromSeconds(2)), "Cancellation held the cache lock.");
        api.Browsers[0].Announce(0, new DnsAnnouncement(WindowsDiscoveryTests.Name, 0)); Assert.Equal(1, api.Resolvers[0].Stops); Assert.Empty(last);
    }
    [Fact]
    public void EarlyCallbackCanStopBeforeStartReturns()
    {
        var api = new FakeDns { EarlyBrowse = true, EarlyResolve = true }; using var discovery = Create(api);
        discovery.Changed += items => { if (items.Count > 0) discovery.Stop(); };
        discovery.Start(); Assert.All(api.Operations, operation => Assert.Equal(1, operation.Stops)); Assert.Equal(0, discovery.Snapshot.ActiveQueries);
    }
    [Fact]
    public void FailedQueryRetriesAfterBackoffAndSwitchingInterfaceCancelsOldEpoch()
    {
        var time = new ManualDeadlineClock(); var api = new FakeDns { FailResolve = true };
        using var discovery = Create(api, time, () => [new("nic", "LAN", "LAN", "192.0.2.1", true, 17)]);
        var failures = 0; discovery.Failed += _ => failures++;
        IReadOnlyList<Receiver> last = []; discovery.Changed += items => last = items;
        discovery.Start(); api.Browsers[0].Announce(0, new DnsAnnouncement(WindowsDiscoveryTests.Name, 120)); Assert.Equal(1, failures);
        api.FailResolve = false; api.Browsers[0].Announce(0, new DnsAnnouncement(WindowsDiscoveryTests.Name, 120)); Assert.Single(api.Resolvers);
        time.Advance(TimeSpan.FromSeconds(1)); discovery.Tick(); Assert.Equal(2, api.Resolvers.Count);
        var old = api.Operations.ToArray(); discovery.SetInterface("nic"); Assert.All(old, operation => Assert.True(operation.IsSettled));
        api.Resolvers[0].Resolve(0, Record()); Assert.Empty(last);
        Assert.All(api.Browsers.Skip(2), operation => Assert.Equal(17u, operation.Index));
        discovery.Dispose(); Assert.All(api.Operations, operation => Assert.True(operation.IsSettled));
    }
    [Fact]
    public void ChangingInterfaceRejectsDueRetriesDuringCatalogPublication()
    {
        var time = new ManualDeadlineClock(); var api = new FakeDns();
        using var discovery = Create(api, time);
        discovery.Start();
        api.Browsers[0].Announce(0, new DnsAnnouncement(Name, 120));
        api.Resolvers[0].Resolve(5, null);
        api.Browsers[1].Announce(5);
        time.Advance(TimeSpan.FromSeconds(1));
        discovery.Changed += _ => discovery.Tick();
        discovery.SetInterface("missing");
        Assert.Equal(2, api.Browsers.Count);
        Assert.Single(api.Resolvers);
        Assert.Equal(0, discovery.Snapshot.ActiveQueries);
    }

    [Fact]
    public void ReentrantAdapterSelectionDoesNotRestartTheNewerSelectionTwice()
    {
        var api = new FakeDns();
        using var discovery = Create(api, adapters: () => [new("second", "LAN", "LAN", "192.0.2.2", true, 22)]);
        discovery.Start();
        discovery.Changed += _ => discovery.SetInterface("second");
        discovery.SetInterface("first");
        Assert.Equal(new uint[] { 0, 0, 22, 22 }, api.Browsers.Select(b => b.Index).ToArray());
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public void AdapterWarningReachesOnlyObserversOfTheCurrentSelection(bool restore)
    {
        var api = new FakeDns();
        using var discovery = Create(api, adapters: () => [new("second", "LAN", "LAN", "192.0.2.2", true, 22)]);
        var first = new List<string>();
        var later = new List<string>();
        discovery.Failed += message =>
        {
            first.Add(message);
            if (restore) discovery.SetInterface("second");
        };
        discovery.Failed += later.Add;
        var typed = new List<string>();
        discovery.FailureReported += failure => typed.Add(failure.Message);
        discovery.Start();
        discovery.SetInterface("missing");
        Assert.Single(first);
        Assert.Equal(later, typed);
        if (restore)
        {
            Assert.Empty(later);
            Assert.Equal(new uint[] { 0, 0, 22, 22 }, api.Browsers.Select(b => b.Index).ToArray());
        }
        else
        {
            Assert.Equal(first, later);
            Assert.Equal(0, discovery.Snapshot.ActiveQueries);
        }
    }

    [Fact]
    public void PeriodicAdapterCheckDoesNotDelayExpiryOrResolveCancellation()
    {
        var time = new ManualDeadlineClock(); var api = new FakeDns(); Action? duringProbe = null;
        using var discovery = Create(api, time, () =>
        {
            duringProbe?.Invoke();
            return [new("wifi", "Wi-Fi", "Wi-Fi", "192.0.2.2", true, 17)];
        });
        discovery.SetInterface("wifi"); discovery.Start();
        time.Advance(TimeSpan.FromSeconds(17));
        api.Browsers[0].Announce(0, new DnsAnnouncement(Name, 5));
        api.Resolvers[0].Resolve(0, Record());
        api.Browsers[0].Announce(0, new DnsAnnouncement("Waiting." + Type, 120));
        Assert.Equal(1, discovery.Snapshot.CachedRecords);
        duringProbe = () =>
        {
            duringProbe = null;
            time.Advance(TimeSpan.FromSeconds(2));
            discovery.Tick();
            Assert.Equal(1, api.Resolvers[1].Stops);
            Assert.Equal(0, discovery.Snapshot.CachedRecords);
            Assert.Equal(2, api.Resolvers.Count);
        };
        time.Advance(TimeSpan.FromSeconds(3));
        discovery.Tick();
        Assert.Null(duringProbe);
        time.Advance(TimeSpan.FromSeconds(1));
        discovery.Tick();
        Assert.Equal(3, api.Resolvers.Count);
        Assert.All(api.Resolvers, resolver => Assert.Equal(17u, resolver.Index));
    }

    [Fact]
    public void RestartRetiresPreviousQueriesBeforeReadingTheNewAdapter()
    {
        var api = new FakeDns(); Action? duringProbe = null;
        using var discovery = Create(api, adapters: () =>
        {
            duringProbe?.Invoke();
            return [new("wired", "LAN", "LAN", "192.0.2.3", true, 22)];
        });
        discovery.Start();
        api.Browsers[0].Announce(0, new DnsAnnouncement(Name, 120));
        var previous = api.Operations.ToArray();
        duringProbe = () =>
        {
            duringProbe = null;
            Assert.All(previous, operation => Assert.Equal(1, operation.Stops));
            Assert.Equal(previous.Length, api.Operations.Count);
        };
        discovery.SetInterface("wired");
        Assert.Null(duringProbe);
        Assert.Equal(new uint[] { 0, 0, 22, 22 }, api.Browsers.Select(b => b.Index).ToArray());
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public void ReentrantTickWaitsForTheSelectedAdapterToBeChecked(bool staysOnline)
    {
        var time = new ManualDeadlineClock(); var api = new FakeDns(); Action? duringProbe = null;
        bool online = true;
        using var discovery = Create(api, time, () =>
        {
            duringProbe?.Invoke();
            return online ? [new("wifi", "Wi-Fi", "Wi-Fi", "192.0.2.2", true, 17)] : [];
        });
        discovery.SetInterface("wifi"); discovery.Start();
        api.Browsers[0].Announce(0, new DnsAnnouncement(Name, 120));
        api.Resolvers[0].Resolve(5, null);
        int? countDuringProbe = null;
        duringProbe = () =>
        {
            duringProbe = null;
            discovery.Tick();
            countDuringProbe = api.Resolvers.Count;
        };
        online = staysOnline;
        time.Advance(TimeSpan.FromSeconds(20));
        discovery.Tick();
        Assert.Equal(1, countDuringProbe);
        Assert.Equal(staysOnline ? 2 : 1, api.Resolvers.Count);
        Assert.All(api.Operations, operation => Assert.Equal(17u, operation.Index));
    }

    [Fact]
    public void TtlExpiresOnlyWhileScanningAndResumedCacheGetsGracePeriod()
    {
        var time = new ManualDeadlineClock(); var api = new FakeDns(); using var discovery = Create(api, time);
        IReadOnlyList<Receiver> last = []; discovery.Changed += items => last = items;
        discovery.Start(); api.Browsers[0].Announce(0, new DnsAnnouncement(WindowsDiscoveryTests.Name, 120)); api.Resolvers[0].Resolve(0, Record());
        discovery.Stop(); time.Advance(TimeSpan.FromMinutes(5)); discovery.Tick(); Assert.Single(last);
        discovery.Start(); time.Advance(TimeSpan.FromSeconds(9)); discovery.Tick(); Assert.Single(last);
        time.Advance(TimeSpan.FromSeconds(1)); discovery.Tick(); Assert.Empty(last);
        api.Browsers[2].Announce(0, new DnsAnnouncement(WindowsDiscoveryTests.Name, 30)); api.Resolvers[1].Resolve(0, Record());
        time.Advance(TimeSpan.FromSeconds(30)); discovery.Tick(); Assert.Empty(last); Assert.Equal(1, api.Resolvers[1].Stops);
    }
    [Fact]
    public void InterfaceChangeHidesOldQueriesBeforeNativeRetirement()
    {
        var api = new FakeDns();
        using var discovery = Create(api);
        discovery.Start();
        api.Browsers[0].Announce(0, new DnsAnnouncement(Name, 120));
        var active = discovery.SnapshotDiagnostics();
        Assert.True(active.Running);
        Assert.Equal(1, active.PendingResolves);
        Assert.Equal(1, active.AdvertisedNames);
        DiscoveryDiagnosticsSnapshot? duringChange = null;
        discovery.Changed += _ => duringChange ??= discovery.SnapshotDiagnostics();
        discovery.SetInterface("unavailable");

        Assert.NotNull(duringChange);
        Assert.True(duringChange.Epoch > active.Epoch);
        Assert.False(duringChange.Running);
        Assert.Null(duringChange.InterfaceAvailable);
        Assert.Equal(0, duringChange.AdvertisedNames);
        Assert.Equal(0, duringChange.PendingResolves);
        Assert.Equal(active.NativeOwners, duringChange.NativeOwners);
    }

    [Fact]
    public void InterfaceAvailabilityDescribesOnlyTheCurrentLookupWhileScanning()
    {
        var api = new FakeDns(); var time = new ManualDeadlineClock();
        var lookupSnapshots = new List<bool?>();
        var failLookup = false;
        WindowsDiscovery? observing = null;
        using var discovery = Create(api, time, adapters: () =>
        {
            lookupSnapshots.Add(observing!.SnapshotDiagnostics().InterfaceAvailable);
            if (failLookup) throw new System.Net.NetworkInformation.NetworkInformationException();
            return [new("nic", "LAN", "LAN", "192.0.2.1", true, 17)];
        });
        observing = discovery;
        bool? Availability() => discovery.SnapshotDiagnostics().InterfaceAvailable;
        var initialAvailability = Availability();

        discovery.SetInterface("nic");
        discovery.Start();
        Assert.True(Availability());
        Assert.Equal(2, api.Browsers.Count);
        time.Advance(TimeSpan.FromSeconds(20)); discovery.Tick();
        Assert.True(Availability());
        Assert.Null(lookupSnapshots[^1]);
        Assert.Equal(2, api.Browsers.Count);

        discovery.Stop();
        Assert.Null(Availability());
        Assert.Null(initialAvailability);
        using var bundle = System.Text.Json.JsonDocument.Parse(DiagnosticExport.Compose("test", "test", null,
            discovery: discovery.SnapshotDiagnostics()));
        Assert.Equal(System.Text.Json.JsonValueKind.Null,
            bundle.RootElement.GetProperty("discovery").GetProperty("interface_available").ValueKind);
        discovery.SetInterface("missing");
        Assert.Null(Availability());
        Assert.Equal(2, lookupSnapshots.Count);

        discovery.Start();
        Assert.False(Availability());
        Assert.Equal(2, api.Browsers.Count);

        var publishedAvailability = new List<bool?>();
        discovery.Changed += _ => publishedAvailability.Add(discovery.SnapshotDiagnostics().InterfaceAvailable);
        discovery.SetInterface("nic");
        Assert.NotEmpty(publishedAvailability);
        Assert.Null(publishedAvailability[0]);
        Assert.True(Availability());
        Assert.Equal(4, api.Browsers.Count);

        failLookup = true;
        discovery.SetInterface("missing");
        Assert.Null(Availability());
        Assert.Equal(4, api.Browsers.Count);
        Assert.Equal(5, lookupSnapshots.Count);

        failLookup = false;
        time.Advance(TimeSpan.FromSeconds(20)); discovery.Tick();
        Assert.False(Availability());
        Assert.Equal(4, api.Browsers.Count);
        Assert.Equal(6, lookupSnapshots.Count);
        Assert.All(lookupSnapshots, observation => Assert.Null(observation));
    }

    [Fact]
    public void PtrAfterRestartExtendsCacheWithoutClaimingAResolvedEndpointOrIdentity()
    {
        var time = new ManualDeadlineClock(); var api = new FakeDns(); using var discovery = Create(api, time);
        discovery.Start();
        api.Browsers[0].Announce(0, new DnsAnnouncement(Name, 120));
        api.Resolvers[0].Resolve(0, Record() with
        {
            Txt = new Dictionary<string, string> { ["deviceid"] = "AA:BB:CC:DD:EE:01", ["tsid"] = "synthetic-stereo" }
        });
        discovery.Stop();
        discovery.Start();
        time.Advance(TimeSpan.FromSeconds(9)); discovery.Tick();
        var before = discovery.SnapshotDiagnostics();
        var resolved = Assert.Single(before.History, entry => entry.Event == DiscoveryTraceEvent.ResolveSucceeded);
        Assert.NotNull(resolved.DeviceToken);
        Assert.NotNull(resolved.StereoToken);
        Assert.NotNull(resolved.EndpointToken);
        Assert.Equal(1, before.CachedRecords);

        api.Browsers[2].Announce(0, new DnsAnnouncement(Name, 30));

        var after = discovery.SnapshotDiagnostics();
        var events = after.History.Where(entry => entry.Sequence > before.RecordedEvents).ToArray();
        Assert.Collection(events,
            entry => Assert.Equal(DiscoveryTraceEvent.AdvertisementAdded, entry.Event),
            entry =>
            {
                Assert.Equal("CachedRecordTtlRefreshed", entry.Event.ToString());
                Assert.Equal(DiscoveryServiceType.Airplay, entry.ServiceType);
                Assert.Equal(resolved.ServiceToken, entry.ServiceToken);
                Assert.Equal(30u, entry.TtlSeconds);
                Assert.Null(entry.DeviceToken);
                Assert.Null(entry.StereoToken);
                Assert.Null(entry.EndpointToken);
                Assert.Null(entry.StereoMetadataPresent);
            });
        Assert.Equal(2, api.Resolvers.Count);
        Assert.Equal(1, after.PendingResolves);

        time.Advance(TimeSpan.FromSeconds(1)); discovery.Tick();
        Assert.Equal(1, discovery.SnapshotDiagnostics().CachedRecords);
        time.Advance(TimeSpan.FromSeconds(29)); discovery.Tick();
        Assert.Equal(0, discovery.SnapshotDiagnostics().CachedRecords);
    }

    [Fact]
    public void RepeatedFakeSessionsSettleWithTheExplicitFakeBoundaryGuarantee()
    {
        var api = new FakeDns(); using var discovery = Create(api);
        for (var i = 0; i < 100; i++)
        {
            discovery.Start(); api.Browsers[^2].Announce(0, new DnsAnnouncement(WindowsDiscoveryTests.Name, 120)); api.Resolvers[^1].Resolve(0, Record()); discovery.Stop();
            Assert.All(api.Operations, operation => Assert.Equal(1, operation.Stops)); Assert.Equal(0, discovery.Snapshot.NativeOwners);
        }
    }
    [Fact]
    public void BrowseResolvedUnicodeInstancePublishesWithoutHelperAndStaysSuppressed()
    {
        var time = new ManualDeadlineClock();
        var api = new FakeDns();
        using var discovery = Create(api, time);
        IReadOnlyList<Receiver> last = [];
        var publications = 0;
        var failures = 0;
        discovery.Changed += items => { last = items; publications++; };
        discovery.Failed += _ => failures++;
        discovery.Start();
        var record = RecordFor(UnicodeName, "192.0.2.10", "synthetic-unicode", "Гостиная");
        api.Browsers[0].Announce(0, new DnsAnnouncement(UnicodeName, 120, record));

        var receiver = Assert.Single(last);
        Assert.Equal("Гостиная", receiver.Name);
        Assert.Equal("synthetic-unicode", receiver.DeviceId);
        Assert.Equal(1, discovery.Snapshot.CachedRecords);
        Assert.Equal(0, discovery.Snapshot.PendingResolves);
        Assert.Empty(api.Resolvers);
        Assert.Equal(0, failures);
        Assert.Equal(1, publications);

        time.Advance(TimeSpan.FromSeconds(20));
        discovery.Tick();
        Assert.Empty(api.Resolvers);
        Assert.Single(last);
        Assert.Equal(1, publications);

        api.Browsers[0].Announce(0, new DnsAnnouncement(UnicodeName, 0,
            RecordFor(UnicodeName, "192.0.2.10", "synthetic-unicode", "Кухня"), AdvertisementUpdate: false));
        Assert.Equal(2, publications);
        Assert.Equal("Кухня", Assert.Single(last).GroupName);
        Assert.Empty(api.Resolvers);
        Assert.Equal(0, failures);
    }

    [Fact]
    public void MetadataOnlyBrowseInvalidationClearsCachedRecordAndRetriesHelper()
    {
        var time = new ManualDeadlineClock();
        var api = new FakeDns();
        using var discovery = Create(api, time);
        IReadOnlyList<Receiver> last = [];
        var publications = 0;
        var failures = 0;
        discovery.Changed += items => { last = items; publications++; };
        discovery.Failed += _ => failures++;
        discovery.Start();
        var record = RecordFor(UnicodeName, "192.0.2.10", "synthetic-unicode", "Гостиная");
        api.Browsers[0].Announce(0, new DnsAnnouncement(UnicodeName, 120, record));
        Assert.Single(last);
        Assert.Equal(1, publications);
        Assert.Empty(api.Resolvers);

        api.Browsers[0].Announce(0, new DnsAnnouncement(UnicodeName, 0, null, AdvertisementUpdate: false));
        Assert.Equal(2, publications);
        Assert.Empty(last);
        Assert.Equal(0, discovery.Snapshot.CachedRecords);
        Assert.Equal(1, discovery.Snapshot.AdvertisedNames);
        var resolver = Assert.Single(api.Resolvers);
        Assert.Equal(1, discovery.Snapshot.PendingResolves);

        resolver.Resolve(0, record);
        Assert.Single(last);
        Assert.Equal(3, publications);
        Assert.Equal(0, discovery.Snapshot.PendingResolves);
        Assert.Equal(0, failures);
    }

    [Fact]
    public void PtrRefreshWithoutWithdrawnDataStartsHelperAndLateInvalidationPreservesNewerHelperResult()
    {
        var api = new FakeDns();
        using var discovery = Create(api);
        IReadOnlyList<Receiver> last = [];
        discovery.Changed += items => last = items;
        discovery.Start();
        var browser = api.Browsers[0];
        browser.Announce(0, new DnsAnnouncement(UnicodeName, 120, RecordFor(UnicodeName)));
        Assert.Single(last);
        browser.Announce(0, new DnsAnnouncement(UnicodeName, 120));
        Assert.Empty(last);
        Assert.Equal(1, discovery.Snapshot.AdvertisedNames);
        var resolver = Assert.Single(api.Resolvers);
        resolver.Resolve(0, RecordFor(UnicodeName, "192.0.2.20"));
        Assert.Equal("192.0.2.20", Assert.Single(last).Address);
        browser.Announce(0, new DnsAnnouncement(UnicodeName, 0, null, AdvertisementUpdate: false));
        Assert.Equal("192.0.2.20", Assert.Single(last).Address);
        Assert.Single(api.Resolvers);
    }

    [Fact]
    public void ReentrantBrowseResolutionSupersedesFailedHelperForRemainingObservers()
    {
        var api = new FakeDns();
        using var discovery = Create(api);
        var initialFailures = 0;
        var obsoleteFailures = 0;
        var recovered = 0;
        discovery.Failed += _ =>
        {
            initialFailures++;
            api.Browsers[0].Announce(0, new DnsAnnouncement(UnicodeName, 0,
                RecordFor(UnicodeName), AdvertisementUpdate: false));
        };
        discovery.Failed += _ => obsoleteFailures++;
        discovery.FailureReported += _ => obsoleteFailures++;
        discovery.ResolveSucceeded += _ => recovered++;
        discovery.Start();
        api.Browsers[0].Announce(0, new DnsAnnouncement(UnicodeName, 120));
        Assert.Single(api.Resolvers).Resolve(5, null);
        Assert.Equal(1, initialFailures);
        Assert.Equal(1, recovered);
        Assert.Equal(1, discovery.Snapshot.CachedRecords);
        Assert.Equal(0, obsoleteFailures);
    }

    [Fact]
    public void BrowseRecordRetiresPendingHelperAndRejectsLateResult()
    {
        var time = new ManualDeadlineClock();
        var api = new FakeDns();
        using var discovery = Create(api, time);
        IReadOnlyList<Receiver> last = [];
        var publications = 0;
        var failures = 0;
        discovery.Changed += items => { last = items; publications++; };
        discovery.Failed += _ => failures++;
        discovery.Start();
        api.Browsers[0].Announce(0, new DnsAnnouncement(UnicodeName, 120));
        var resolver = Assert.Single(api.Resolvers);
        Assert.Equal(0, discovery.Snapshot.CachedRecords);

        api.Browsers[0].Announce(0, new DnsAnnouncement(UnicodeName, 0,
            RecordFor(UnicodeName, "192.0.2.20", "synthetic-unicode"), AdvertisementUpdate: false));
        Assert.Equal(1, resolver.Stops);
        Assert.True(resolver.IsSettled);
        Assert.Equal(0, discovery.Snapshot.PendingResolves);
        Assert.Equal(1, discovery.Snapshot.CachedRecords);
        Assert.Equal("192.0.2.20", Assert.Single(last).Address);
        Assert.Equal(0, failures);

        var before = publications;
        resolver.Resolve(0, RecordFor(UnicodeName, "192.0.2.99", "synthetic-unicode"));
        Assert.Equal("192.0.2.20", Assert.Single(last).Address);
        Assert.Equal(before, publications);
        Assert.Equal(0, failures);
        time.Advance(TimeSpan.FromSeconds(20));
        discovery.Tick();
        Assert.Single(api.Resolvers);
        Assert.Equal(0, failures);
    }

    [Fact]
    public void MalformedBrowseRecordFallsBackToExistingHelperPath()
    {
        var api = new FakeDns();
        using var discovery = Create(api);
        var failures = 0;
        var typedFailures = 0;
        discovery.Failed += _ => failures++;
        discovery.FailureReported += _ => typedFailures++;
        discovery.Start();
        const string otherName = "Other._airplay._tcp.local";
        var invalid = new ServiceRecord(otherName, Type, "not-an-ip", 7000,
            new Dictionary<string, string> { ["deviceid"] = "synthetic-other" });
        api.Browsers[0].Announce(0,
            new DnsAnnouncement(Name, 120),
            new DnsAnnouncement(otherName, 120, invalid));

        Assert.Equal(2, api.Resolvers.Count);
        Assert.Equal(0, discovery.Snapshot.CachedRecords);
        Assert.Equal(0, failures);
        Assert.Equal(0, typedFailures);
        api.Resolvers[0].Resolve(5, null);
        Assert.Equal(1, failures);
        Assert.Equal(1, typedFailures);
        Assert.Equal(1, api.Resolvers[0].Stops);
    }

    [Fact]
    public void BrowseResolutionOnlyRecordForUnadvertisedNameIsIgnored()
    {
        var api = new FakeDns();
        using var discovery = Create(api);
        var publications = 0;
        var failures = 0;
        discovery.Changed += _ => publications++;
        discovery.Failed += _ => failures++;
        discovery.Start();
        const string ghost = "Ghost._airplay._tcp.local";
        var record = RecordFor(ghost, "192.0.2.30", "synthetic-ghost");
        api.Browsers[0].Announce(0, new DnsAnnouncement(ghost, 0, record, AdvertisementUpdate: false));
        Assert.Equal(0, publications);
        Assert.Equal(0, failures);
        Assert.Equal(0, discovery.Snapshot.AdvertisedNames);
        Assert.Equal(0, discovery.Snapshot.CachedRecords);
        Assert.Empty(api.Resolvers);

        api.Browsers[0].Announce(0, new DnsAnnouncement(ghost, 120, record, AdvertisementUpdate: false));
        Assert.Equal(0, discovery.Snapshot.AdvertisedNames);
        Assert.Equal(0, discovery.Snapshot.CachedRecords);
        Assert.Empty(api.Resolvers);
    }

    [Fact]
    public void BrowseResolutionCannotResurrectAfterSelectedAdapterPause()
    {
        var api = new FakeDns();
        using var discovery = Create(api, adapters: () => [new("wifi", "Wi-Fi", "Wi-Fi", "192.0.2.2", true, 17)]);
        IReadOnlyList<Receiver> last = [];
        var publications = 0;
        var failures = 0;
        discovery.Changed += items => { last = items; publications++; };
        discovery.Failed += _ => failures++;
        discovery.SetInterface("wifi");
        discovery.Start();
        var oldBrowser = api.Browsers[0];
        Assert.All(api.Browsers, operation => Assert.Equal(17u, operation.Index));
        var record = RecordFor(UnicodeName, "192.0.2.10", "synthetic-unicode");
        oldBrowser.Announce(0, new DnsAnnouncement(UnicodeName, 120, record));
        Assert.Equal("192.0.2.10", Assert.Single(last).Address);
        Assert.Equal(1, discovery.Snapshot.CachedRecords);
        var operations = api.Operations.Count;

        discovery.SetInterface("missing");
        Assert.Empty(last);
        Assert.Equal(0, discovery.Snapshot.CachedRecords);
        Assert.Equal(0, discovery.Snapshot.AdvertisedNames);
        Assert.Equal(operations, api.Operations.Count);
        Assert.All(api.Operations, operation => Assert.True(operation.IsSettled));
        var afterSwitch = publications;
        var failuresAfterSwitch = failures;
        Assert.Equal(1, failuresAfterSwitch);

        oldBrowser.Announce(0, new DnsAnnouncement(UnicodeName, 0, record, AdvertisementUpdate: false));
        oldBrowser.Announce(0, new DnsAnnouncement(UnicodeName, 120, record));
        Assert.Equal(afterSwitch, publications);
        Assert.Equal(failuresAfterSwitch, failures);
        Assert.Empty(last);
        Assert.Equal(0, discovery.Snapshot.AdvertisedNames);
        Assert.Equal(0, discovery.Snapshot.CachedRecords);
        Assert.Equal(operations, api.Operations.Count);
        Assert.All(api.Operations, operation => Assert.Equal(17u, operation.Index));
    }

    [Fact]
    public void AsciiBrowseRecordSeedsCatalogThenRefreshCycleStillUsesHelper()
    {
        var time = new ManualDeadlineClock();
        var api = new FakeDns();
        using var discovery = Create(api, time);
        var resolutions = new List<DiscoveryResolveAttempt>();
        discovery.ResolveSucceeded += resolutions.Add;
        IReadOnlyList<Receiver> last = [];
        discovery.Changed += items => last = items;
        discovery.Start();
        api.Browsers[0].Announce(0, new DnsAnnouncement(Name, 120, RecordFor(Name)));
        Assert.Equal("192.0.2.10", Assert.Single(last).Address);
        Assert.Empty(api.Resolvers);

        time.Advance(TimeSpan.FromSeconds(20) - TimeSpan.FromTicks(1));
        discovery.Tick();
        Assert.Empty(api.Resolvers);
        time.Advance(TimeSpan.FromTicks(1));
        discovery.Tick();
        var resolver = Assert.Single(api.Resolvers);
        resolver.Resolve(0, RecordFor(Name, "192.0.2.20"));
        Assert.Equal("192.0.2.20", Assert.Single(last).Address);
        Assert.Equal(1, discovery.Snapshot.CachedRecords);

        // Native browse reassembles its old record on a PTR-only refresh. A
        // renewal of unchanged components also carries that same data.
        var browser = api.Browsers[0];
        time.Advance(1);
        browser.Announce(0, new DnsAnnouncement(Name, 120, RecordFor(Name))
            { RecordLifetime = TimeSpan.FromSeconds(99) });
        Assert.Equal("192.0.2.20", Assert.Single(last).Address);
        var recased = Name.ToUpperInvariant();
        browser.Announce(0, new DnsAnnouncement(recased, 120, RecordFor(recased)));
        Assert.Equal("192.0.2.20", Assert.Single(last).Address);
        var renewed = new DnsAnnouncement(Name, 0, RecordFor(Name), AdvertisementUpdate: false)
            { RecordLifetime = TimeSpan.FromSeconds(120) };
        browser.Announce(0, renewed);
        Assert.Equal("192.0.2.20", Assert.Single(last).Address);
        Assert.Equal(2, resolutions.Count);
        Assert.True(discovery.IsCurrent(resolutions[1]));

        time.Advance(19);
        discovery.Tick();
        Assert.Equal(2, api.Resolvers.Count);
        var refresh = api.Resolvers[1];
        browser.Announce(0, renewed);
        Assert.Equal(0, refresh.Stops);
        Assert.Equal(1, discovery.Snapshot.PendingResolves);
        Assert.Equal("192.0.2.20", Assert.Single(last).Address);

        browser.Announce(0, renewed with { Record = RecordFor(Name, "192.0.2.30") });
        Assert.Equal(1, refresh.Stops);
        Assert.Equal(0, discovery.Snapshot.PendingResolves);
        refresh.Resolve(0, RecordFor(Name, "192.0.2.40"));
        Assert.Equal("192.0.2.30", Assert.Single(last).Address);
        Assert.Equal(3, resolutions.Count);
    }

    [Fact]
    public void UnchangedBrowseRenewalExtendsCacheWithoutMovingTheHelperRefresh()
    {
        var time = new ManualDeadlineClock();
        var api = new FakeDns();
        using var discovery = Create(api, time);
        var successes = 0;
        discovery.ResolveSucceeded += _ => successes++;
        discovery.Start();
        var browser = api.Browsers[0];
        browser.Announce(0, new DnsAnnouncement(Name, 120, RecordFor(Name))
            { RecordLifetime = TimeSpan.FromSeconds(3) });
        time.Advance(2);
        var renewal = new DnsAnnouncement(Name, 0, RecordFor(Name), AdvertisementUpdate: false)
            { RecordLifetime = TimeSpan.FromSeconds(30) };
        browser.Announce(0, renewal);
        time.Advance(1);
        discovery.Tick();
        Assert.Equal(1, discovery.Snapshot.CachedRecords);
        Assert.Empty(api.Resolvers);
        time.Advance(17);
        discovery.Tick();
        var pending = Assert.Single(api.Resolvers);
        browser.Announce(0, renewal);
        Assert.Equal(0, pending.Stops);
        Assert.Equal(1, discovery.Snapshot.PendingResolves);
        Assert.Equal(1, successes);
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public void WithdrawnOrExpiredBrowseEvidenceCanBeLearnedAgainAfterHelperSuccess(bool expires)
    {
        var time = new ManualDeadlineClock();
        var api = new FakeDns();
        using var discovery = Create(api, time);
        IReadOnlyList<Receiver> last = [];
        discovery.Changed += items => last = items;
        discovery.Start();
        var browser = api.Browsers[0];
        browser.Announce(0, new DnsAnnouncement(Name, 120, RecordFor(Name))
            { RecordLifetime = TimeSpan.FromSeconds(25) });
        time.Advance(20);
        discovery.Tick();
        Assert.Single(api.Resolvers).Resolve(0, RecordFor(Name, "192.0.2.20"));
        if (expires)
        {
            time.Advance(5);
            discovery.Tick();
        }
        else browser.Announce(0, new DnsAnnouncement(Name, 0, null, AdvertisementUpdate: false));
        Assert.Equal("192.0.2.20", Assert.Single(last).Address);
        browser.Announce(0, new DnsAnnouncement(Name, 0, RecordFor(Name), AdvertisementUpdate: false)
            { RecordLifetime = TimeSpan.FromSeconds(30) });
        Assert.Equal("192.0.2.10", Assert.Single(last).Address);
        Assert.Single(api.Resolvers);
    }

    [Fact]
    public void PositivePtrAfterExpiryRetiresOldHelperEvenBeforeMaintenance()
    {
        var time = new ManualDeadlineClock();
        var api = new FakeDns();
        using var discovery = Create(api, time);
        var publications = new List<string>();
        discovery.Changed += items => publications.AddRange(items.Select(receiver => receiver.Address));
        discovery.Start();
        var browser = api.Browsers[0];
        browser.Announce(0, new DnsAnnouncement(Name, 1));
        var first = Assert.Single(api.Resolvers);
        time.Advance(1);
        browser.Announce(0, new DnsAnnouncement(Name, 120));
        Assert.Equal(1, first.Stops);
        Assert.Equal(2, api.Resolvers.Count);
        first.Resolve(0, RecordFor(Name, "192.0.2.10"));
        Assert.Empty(publications);
        Assert.Equal(1, discovery.Snapshot.PendingResolves);
        api.Resolvers[1].Resolve(0, RecordFor(Name, "192.0.2.20"));
        first.Resolve(0, RecordFor(Name, "192.0.2.10"));
        Assert.Equal("192.0.2.20", Assert.Single(publications));
    }

    private static WindowsDiscovery Create(FakeDns api, ManualDeadlineClock? time = null, Func<IReadOnlyList<DiscoveryAdapter>>? adapters = null, Func<bool>? dnsAvailable = null)
        => new(api, time ?? new(), adapters ?? (() => []), _ => { }, dnsAvailable: dnsAvailable);
    private sealed class FakeDns : IDnsServiceApi
    {
        public List<Operation> Operations { get; } = [];
        public List<Operation> Browsers => Operations.Where(operation => !operation.IsResolve).ToList();
        public List<Operation> Resolvers => Operations.Where(operation => operation.IsResolve).ToList();
        public bool EarlyBrowse, EarlyResolve, FailResolve, FailBrowse;
        public IDnsServiceOperation CreateBrowse(string type, uint index, Action<uint, IReadOnlyList<DnsAnnouncement>> callback) => Create(type, index, callback, null);
        public IDnsServiceOperation CreateResolve(string instance, string type, uint index, Action<uint, ServiceRecord?> callback) => Create(instance, index, null, callback);
        private Operation Create(string name, uint index, Action<uint, IReadOnlyList<DnsAnnouncement>>? browse, Action<uint, ServiceRecord?>? resolve)
        {
            var operation = new Operation(this, Operations.Count + 1, name, index, browse, resolve); Operations.Add(operation); return operation;
        }
    }
    private sealed class Operation(FakeDns owner, long token, string name, uint index, Action<uint, IReadOnlyList<DnsAnnouncement>>? browse, Action<uint, ServiceRecord?>? resolve) : IDnsServiceOperation
    {
        public long Token => token;
        public string Name => name;
        public uint Index => index;
        public bool IsResolve => resolve is not null;
        public bool IsSettled { get; private set; }
        public int Stops { get; private set; }
        public Action? DuringStop;
        public event Action? Settled;
        public event Action<string>? CancellationFailed { add { } remove { } }
        public event Action<string>? CallbackFailed { add { } remove { } }
        public uint Start()
        {
            if (IsResolve ? owner.FailResolve : owner.FailBrowse) { Settle(); throw new Win32Exception(87); }
            if (IsResolve && owner.EarlyResolve) Resolve(0, Record());
            if (!IsResolve && owner.EarlyBrowse) Announce(0, new DnsAnnouncement(WindowsDiscoveryTests.Name, 120)); return 9506;
        }
        public uint Cancel() { if (IsSettled) return 0; Stops++; DuringStop?.Invoke(); Settle(); return 0; }
        public void Announce(uint status, params DnsAnnouncement[] values) => browse!(status, values);
        public void Resolve(uint status, ServiceRecord? value) => resolve!(status, value);
        private void Settle() { if (IsSettled) return; IsSettled = true; Settled?.Invoke(); }
    }
}
