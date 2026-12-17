using System.Windows;
using System.Windows.Threading;
using AirFlash.App.Services;
using AirFlash.App.ViewModels;
using AirFlash.Core;
using static AirFlash.App.Verification.UiSmoke;

namespace AirFlash.App.Verification;

internal static class UiDiscoveryNotices
{
    private const string Type = "_airplay._tcp.local";
    private const string First = "First." + Type;
    private const string Other = "Other." + Type;

    public static async Task RunAsync(List<string> checks)
    {
        var dispatcher = Application.Current.Dispatcher;
        var clock = new Clock();
        var dns = new Dns();
        using var discovery = new WindowsDiscovery(dns, clock, () => [], _ => { });
        var failures = new List<string>();
        var catalogs = 0;
        discovery.Failed += failures.Add;
        discovery.Changed += _ => catalogs++;
        await using var app = new AppViewModel(new MemoryStore(), discovery, new MockAutostart(),
            new MockAudio(), new MockFactory(), dispatcher);

        void Tick(int seconds) { clock.Advance(seconds); discovery.Tick(); }
        Task Drain() => dispatcher.InvokeAsync(() => { }, DispatcherPriority.ApplicationIdle).Task;
        static ServiceRecord Record(string name) => new(name, Type,
            name == First ? "192.0.2.1" : "192.0.2.2", 7000, new Dictionary<string, string>
            {
                ["deviceid"] = name == First ? "001122334455" : "66778899aabb"
            });

        discovery.Start();
        dns.Browse(0, [new(First, 300), new(Other, 300)]);
        dns.Resolve[First](0, Record(First));
        dns.Resolve[Other](0, Record(Other));
        await Drain();
        var initial = catalogs;

        Tick(20);
        var expired = dns.Resolve[First];
        dns.Resolve[Other](0, Record(Other));
        Tick(5);
        await Drain();
        if (failures.Count != 1 || !app.HasNotice || app.Notice != failures[0])
            throw new InvalidOperationException("Expected the current timeout in the banner and the text event.");

        Tick(1);
        expired(0, Record(First));
        await Drain();
        if (!app.HasNotice) throw new InvalidOperationException("An expired reply cleared the timeout.");
        dns.Resolve[First](0, Record(First));
        await Drain();
        if (app.HasNotice || app.ErrorDetails.Length != 0 || catalogs != initial || failures.Count != 1)
            throw new InvalidOperationException("An identical successful retry must clear the timeout without republishing the catalog.");
        checks.Add("only a current successful lookup clears the timeout even when receiver data is unchanged");

        Tick(20);
        dns.Resolve[First](5, null);
        dns.Resolve[Other](0, Record(Other));
        await Drain();
        if (!app.HasNotice || failures.Count != 2 || app.Notice != failures[1])
            throw new InvalidOperationException("Another service cleared the current failure.");
        Tick(1);
        dns.Resolve[First](0, Record(First));
        app.ShowError(new IOException(failures[1]));
        await Drain();
        if (!app.HasNotice || app.Notice != failures[1])
            throw new InvalidOperationException("A queued recovery cleared a replacement error with identical text.");
        checks.Add("other services and a replacement warning with the same text are independent of recovery");

        Tick(20);
        dns.Resolve[Other](0, Record(Other));
        Tick(5);
        await Drain();
        if (!app.HasNotice || failures.Count != 3 || app.Notice != failures[2])
            throw new InvalidOperationException("Expected a second timeout before restarting discovery.");
        Tick(1);
        dns.Resolve[First](0, Record(First));
        discovery.Stop();
        discovery.Start();
        await Drain();
        if (!app.HasNotice) throw new InvalidOperationException("A queued success survived a discovery restart.");
        dns.Browse(0, [new(First, 300)]);
        dns.Resolve[First](0, Record(First));
        await Drain();
        if (app.HasNotice || app.Notice.Length != 0) throw new InvalidOperationException("A fresh lookup did not retire the earlier retry.");
        checks.Add("a fresh lookup after restart can clear the warning while an older queued success cannot");

        dns.Browse(0, [new(Other, 300)]);
        dns.Resolve[Other](0, Record(Other));
        await Drain();
        var active = app.AllReceivers.Single(r => r.DeviceId == "001122334455");
        await app.Session.StartAsync(active, app.Settings);
        await Until(() => app.Snapshot.State == PlaybackState.Streaming);
        var previous = failures.Count;
        Tick(20);
        dns.Resolve[Other](5, null);
        await Drain();
        if (failures.Count != previous + 1 || app.HasNotice || app.ErrorDetails.Length != 0)
            throw new InvalidOperationException("An unrelated retry changed playback details or lost its text event.");
        checks.Add("an unrelated lookup failure during playback still reaches text observers without replacing playback details");

        Tick(5);
        await Drain();
        if (!app.HasNotice || app.Notice != failures.Last() || !app.Notice.Contains(First))
            throw new InvalidOperationException("The active receiver timeout was hidden.");
        checks.Add("the active receiver timeout remains visible while streaming");
    }

    private sealed class Clock : TimeProvider
    {
        private long _seconds;
        public override long TimestampFrequency => 1;
        public override long GetTimestamp() => _seconds;
        public void Advance(int seconds) => _seconds += seconds;
    }

    private sealed class Dns : IDnsServiceApi
    {
        private long _next;
        public Action<uint, IReadOnlyList<DnsAnnouncement>> Browse { get; private set; } = null!;
        public Dictionary<string, Action<uint, ServiceRecord?>> Resolve { get; } = [];
        public IDnsServiceOperation CreateBrowse(string type, uint interfaceIndex, Action<uint, IReadOnlyList<DnsAnnouncement>> callback)
        {
            if (type == Type) Browse = callback;
            return new Operation(++_next, type, false);
        }
        public IDnsServiceOperation CreateResolve(string name, string type, uint interfaceIndex, Action<uint, ServiceRecord?> callback)
        {
            Resolve[name] = callback;
            return new Operation(++_next, name, true);
        }
    }

    private sealed class Operation(long token, string name, bool resolve) : IDnsServiceOperation
    {
        public long Token => token;
        public string Name => name;
        public bool IsResolve => resolve;
        public bool IsSettled { get; private set; }
        public event Action? Settled;
        public event Action<string>? CancellationFailed { add { } remove { } }
        public event Action<string>? CallbackFailed { add { } remove { } }
        public uint Start() => 9506;
        public uint Cancel() { IsSettled = true; Settled?.Invoke(); return 0; }
    }
}
