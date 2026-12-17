using System.Collections.Concurrent;
using System.ComponentModel;
using System.Net;
using System.Runtime.InteropServices;
using AirFlash.Core;

namespace AirFlash.App.Services;

internal interface INativeDnsCalls
{
    uint StartResolve(IntPtr request, IntPtr cancel);
    uint StartBrowse(IntPtr request, IntPtr cancel);
    uint CancelResolve(IntPtr cancel);
    uint CancelBrowse(IntPtr cancel);
    void FreeInstance(IntPtr instance);
    void FreeRecords(IntPtr records);
}

internal sealed class NativeDnsServiceApi(INativeDnsCalls? calls = null, TimeProvider? clock = null) : IDnsServiceApi
{
    internal const int OwnerLimit = 128;
    private const uint RequestPending = 9506, Cancelled = 1223;
    private static readonly object Admission = new();
    private static readonly ConcurrentDictionary<long, Operation> Owners = new();
    private static long _allocatedBuffers, _releasedOwners;
    [ThreadStatic] private static int _dispatchDepth;
    private readonly INativeDnsCalls _calls = calls ?? WindowsCalls.Instance;

    internal static int CurrentOwnerCount => Owners.Count;
    internal static long AllocatedBufferCount => Interlocked.Read(ref _allocatedBuffers);
    internal static long ReleasedOwnerCount => Interlocked.Read(ref _releasedOwners);
    internal static int RetainedResolveOwnerCount => Owners.Values.Count(owner => owner.IsResolve && owner.IsRetired);

    // Fixture teardown only: the fake boundary independently joins every worker
    // before calling this. Windows DNS exposes no corresponding resolve signal.
    // This is never a production settlement path or proof of OS quiescence.
    internal static void SettleQuiescentTestBoundary(INativeDnsCalls calls)
    {
        if (calls is WindowsCalls) throw new InvalidOperationException("A real Windows DNS boundary cannot be settled by a fixture.");
        foreach (var owner in Owners.Values.Where(owner => ReferenceEquals(owner.Calls, calls)))
            owner.SettleQuiescentTestBoundary();
    }
    internal static Task PendingCancellationWorkers(INativeDnsCalls calls)
        => Task.WhenAll(Owners.Values.Where(owner => ReferenceEquals(owner.Calls, calls)).Select(owner => owner.CancellationWorker));

    public IDnsServiceOperation CreateBrowse(string type, uint interfaceIndex, Action<uint, IReadOnlyList<DnsAnnouncement>> callback)
    {
        ArgumentNullException.ThrowIfNull(callback);
        return Create(type, type, interfaceIndex, callback, null);
    }

    public IDnsServiceOperation CreateResolve(string name, string type, uint interfaceIndex, Action<uint, ServiceRecord?> callback)
    {
        ArgumentNullException.ThrowIfNull(callback);
        return Create(name, type, interfaceIndex, null, callback);
    }

    private Operation Create(string name, string type, uint index, Action<uint, IReadOnlyList<DnsAnnouncement>>? browse, Action<uint, ServiceRecord?>? resolve)
    {
        if (IntPtr.Size != 8) throw new PlatformNotSupportedException("Windows DNS-SD discovery requires a 64-bit process.");
        ArgumentException.ThrowIfNullOrEmpty(name);
        lock (Admission)
        {
            // Retained owners from every instance count, including previous discovery epochs.
            if (Owners.Count >= OwnerLimit) throw new DnsServiceCapacityException();
            var token = DnsServiceOwnership.Acquire();
            try
            {
                var operation = new Operation(token, name, type, index, _calls, clock ?? TimeProvider.System, browse, resolve);
                Owners[operation.Token] = operation;
                return operation;
            }
            catch { DnsServiceOwnership.Release(); throw; }
        }
    }

    [UnmanagedFunctionPointer(CallingConvention.Winapi)]
    internal delegate void BrowseCallback(uint status, IntPtr context, IntPtr records);
    [UnmanagedFunctionPointer(CallingConvention.Winapi)]
    internal delegate void ResolveCallback(uint status, IntPtr context, IntPtr instance);
    private static readonly BrowseCallback BrowseThunk = (status, context, records) => DispatchBrowse(status, context, records);
    private static readonly ResolveCallback ResolveThunk = (status, context, instance) => DispatchResolve(status, context, instance);

    internal static void DispatchBrowse(uint status, IntPtr context, IntPtr records, INativeDnsCalls? fallbackCalls = null)
    {
        ++_dispatchDepth;
        try
        {
            if (Owners.TryGetValue(context.ToInt64(), out var owner) && !owner.IsResolve) owner.Browse(status, records);
            else if (records != IntPtr.Zero) (fallbackCalls ?? WindowsCalls.Instance).FreeRecords(records);
        }
        catch (Exception error) { TraceFailure("DNS-SD browse thunk", error); }
        finally { --_dispatchDepth; }
    }

    internal static void DispatchResolve(uint status, IntPtr context, IntPtr instance, INativeDnsCalls? fallbackCalls = null)
    {
        ++_dispatchDepth;
        try
        {
            if (Owners.TryGetValue(context.ToInt64(), out var owner) && owner.IsResolve) owner.Resolve(status, instance);
            else if (instance != IntPtr.Zero) (fallbackCalls ?? WindowsCalls.Instance).FreeInstance(instance);
        }
        catch (Exception error) { TraceFailure("DNS-SD resolve thunk", error); }
        finally { --_dispatchDepth; }
    }

    private sealed class Operation : IDnsServiceOperation
    {
        private readonly object _gate = new();
        private readonly INativeDnsCalls _calls;
        private readonly string _type;
        private readonly TimeProvider _clock;
        private readonly long _origin;
        private Action<uint, IReadOnlyList<DnsAnnouncement>>? _browse;
        private Action<uint, ServiceRecord?>? _resolve;
        private IntPtr _name, _request, _cancel;
        private readonly Dictionary<string, BrowseInstanceState> _browseInstances = new(StringComparer.OrdinalIgnoreCase);
        private readonly Dictionary<string, HashSet<string>> _targetInstances = new(StringComparer.OrdinalIgnoreCase);
        private readonly Dictionary<string, BrowseAddress> _browseAddresses = new(StringComparer.OrdinalIgnoreCase);
        private bool _startInvoked, _startReturned, _cancelRequested, _cancelIssued, _cancelScheduled, _terminal, _released;
        private int _activeCalls, _activeCallbacks;
        private Task _cancellationWorker = Task.CompletedTask;
        private uint _startStatus = RequestPending, _cancelStatus;
        public long Token { get; }
        public string Name { get; }
        public bool IsResolve { get; }
        internal INativeDnsCalls Calls => _calls;
        internal bool IsRetired { get { lock (_gate) return _cancelRequested || _terminal; } }
        internal Task CancellationWorker { get { lock (_gate) return _cancellationWorker; } }
        public bool IsSettled { get { lock (_gate) return _released; } }
        public event Action? Settled;
        public event Action<string>? CancellationFailed;
        public event Action<string>? CallbackFailed;

        public Operation(long token, string name, string type, uint index, INativeDnsCalls calls, TimeProvider clock,
            Action<uint, IReadOnlyList<DnsAnnouncement>>? browse, Action<uint, ServiceRecord?>? resolve)
        {
            _clock = clock; _origin = clock.GetTimestamp();
            Token = token; Name = name; _type = type; _calls = calls; _browse = browse; _resolve = resolve; IsResolve = resolve is not null;
            try
            {
                _name = Marshal.StringToHGlobalUni(name); Interlocked.Increment(ref _allocatedBuffers);
                _request = Allocate(Marshal.SizeOf<NativeServiceRequest>());
                _cancel = Allocate(IntPtr.Size); Marshal.WriteIntPtr(_cancel, IntPtr.Zero);
                Marshal.StructureToPtr(new NativeServiceRequest
                {
                    Version = 1, InterfaceIndex = index, QueryName = _name, Context = new(Token),
                    Callback = IsResolve ? Marshal.GetFunctionPointerForDelegate(ResolveThunk) : Marshal.GetFunctionPointerForDelegate(BrowseThunk)
                }, _request, false);
            }
            catch { FreeInputs(); throw; }
        }

        public uint Start()
        {
            lock (_gate)
            {
                if (_released || _cancelRequested && !_startInvoked) return Cancelled;
                if (_startInvoked) return _startStatus;
                _startInvoked = true; ++_activeCalls;
            }
            uint status = 0;
            bool returned = false, neverEntered = false;
            try
            {
                status = IsResolve ? _calls.StartResolve(_request, _cancel) : _calls.StartBrowse(_request, _cancel);
                returned = true;
                return status;
            }
            catch (Exception error) when (error is DllNotFoundException or EntryPointNotFoundException or BadImageFormatException)
            {
                neverEntered = true;
                throw;
            }
            finally
            {
                Action? settled; bool cancel;
                lock (_gate)
                {
                    _startReturned = true; _startStatus = status; --_activeCalls;
                    // DNS-SD documents pending as its only successful start result.
                    // Loader failures never entered native code. An ambiguous injected
                    // boundary exception is retained rather than assumed unaccepted.
                    if (neverEntered || returned && status != RequestPending) _terminal = true;
                    cancel = _cancelRequested && !_terminal && !_cancelIssued && !_cancelScheduled;
                    settled = ReleaseIfSafe();
                }
                Notify(settled);
                if (cancel) Cancel();
            }
        }

        public uint Cancel()
        {
            Action? settled = null;
            bool callNative = false, queue = false;
            lock (_gate)
            {
                _cancelRequested = true; _browse = null; _resolve = null;
                ClearBrowseState();
                if (_released) return 0;
                if (!_startInvoked) { _terminal = true; settled = ReleaseIfSafe(); }
                // The native cancel handle is written by Start. An inline callback may
                // request cancellation before that call returns: queue, never wait for it.
                else if (!_startReturned || _terminal || _cancelIssued) return _cancelStatus;
                // Cancellation ordering/reentrancy is undocumented. The callback
                // must never wait for a cancel call that could join that same callback,
                // including callback A retiring a different operation B.
                else if (_activeCallbacks != 0 || _dispatchDepth != 0 || _cancelScheduled)
                    queue = ScheduleIfReady();
                else { _cancelIssued = true; ++_activeCalls; callNative = true; }
            }
            Notify(settled);
            if (queue) QueueCancellation();
            if (!callNative) return 0;
            return InvokeCancellation(deferred: false);
        }

        private uint InvokeCancellation(bool deferred)
        {
            uint status = 0;
            bool returned = false;
            Exception? failure = null;
            try
            {
                status = IsResolve ? _calls.CancelResolve(_cancel) : _calls.CancelBrowse(_cancel);
                returned = true;
                return status;
            }
            catch (Exception error)
            {
                failure = error;
                if (!deferred) throw;
                return 0;
            }
            finally
            {
                Action? settled;
                Action<string>? failed = null;
                string? message = null;
                lock (_gate)
                {
                    if (returned) _cancelStatus = status;
                    --_activeCalls;
                    if (deferred && (failure is not null || returned && status != 0))
                    {
                        failed = CancellationFailed;
                        message = failure?.Message ?? new Win32Exception(unchecked((int)status)).Message;
                    }
                    settled = ReleaseIfSafe();
                }
                Notify(settled);
                NotifyFailure(failed, message);
            }
        }

        // Must be called under _gate. The callback exit or Start return supplies
        // the missing eligibility transition; no worker waits on either frame.
        private bool ScheduleIfReady()
        {
            if (_released || _terminal || !_cancelRequested || !_startReturned ||
                _activeCallbacks != 0 || _cancelIssued || _cancelScheduled) return false;
            _cancelScheduled = true;
            return true;
        }

        private void QueueCancellation()
        {
            try
            {
                lock (_gate) _cancellationWorker = Task.Run(RunQueuedCancellation);
            }
            catch (Exception error)
            {
                Action<string>? failed;
                lock (_gate) { _cancelScheduled = false; failed = CancellationFailed; }
                NotifyFailure(failed, error.Message);
            }
        }

        private void RunQueuedCancellation()
        {
            lock (_gate)
            {
                _cancelScheduled = false;
                if (_released || _terminal || !_startReturned || _activeCallbacks != 0 || _cancelIssued) return;
                _cancelIssued = true; ++_activeCalls;
            }
            InvokeCancellation(deferred: true);
        }

        private bool EnterCallback(bool terminal)
        {
            lock (_gate)
            {
                if (_released) return false;
                ++_activeCallbacks;
                if (terminal) _terminal = true;
                return true;
            }
        }

        public void Resolve(uint status, IntPtr instance)
        {
            // Neither a result nor an error status proves query completion. The
            // resolve API has no documented final cancellation notification.
            bool entered = EnterCallback(false);
            try
            {
                if (!entered) return;
                Action<uint, ServiceRecord?>? callback;
                lock (_gate) callback = _resolve;
                if (callback is not null) callback(status, status == 0 && instance != IntPtr.Zero ? ReadInstance(instance) : null);
            }
            catch (Exception error) { NotifyFailure(CallbackFailed, error.Message); }
            finally
            {
                try { if (instance != IntPtr.Zero) _calls.FreeInstance(instance); }
                catch (Exception error) { NotifyFailure(CallbackFailed, error.Message); }
                finally { if (entered) ExitCallback(); }
            }
        }

        public void Browse(uint status, IntPtr records)
        {
            // DnsServiceBrowseCancel promises a final ERROR_CANCELLED (1223)
            // callback. Other errors, including ERROR_OPERATION_ABORTED (995),
            // do not prove that the asynchronous browse is finished.
            bool entered = EnterCallback(status == Cancelled);
            try
            {
                if (!entered) return;
                Action<uint, IReadOnlyList<DnsAnnouncement>>? callback;
                IReadOnlyList<DnsAnnouncement> announcements = Array.Empty<DnsAnnouncement>();
                lock (_gate) callback = _browse;
                if (callback is not null && status == 0)
                {
                    // Parse the native record list before taking the state lock so
                    // dense browse frames do not block Cancel/Start/IsSettled.
                    var frame = ParseBrowseFrame(records, _type);
                    lock (_gate)
                    {
                        callback = _browse;
                        if (callback is not null) announcements = MergeBrowseFrame(frame);
                    }
                }
                if (callback is not null) callback(status, announcements);
            }
            catch (Exception error) { NotifyFailure(CallbackFailed, error.Message); }
            finally
            {
                try { if (records != IntPtr.Zero) _calls.FreeRecords(records); }
                catch (Exception error) { NotifyFailure(CallbackFailed, error.Message); }
                finally { if (entered) ExitCallback(); }
            }
        }

        private ServiceRecord? ReadInstance(IntPtr instance)
        {
            var info = Marshal.PtrToStructure<NativeServiceInstance>(instance);
            if (info.Ipv4 == IntPtr.Zero || info.Port == 0 || info.Count > 256 ||
                info.Count != 0 && (info.Keys == IntPtr.Zero || info.Values == IntPtr.Zero)) return null;
            var address = new byte[4]; Marshal.Copy(info.Ipv4, address, 0, address.Length);
            var txt = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            for (int i = 0; i < info.Count; ++i)
            {
                var key = Marshal.PtrToStringUni(Marshal.ReadIntPtr(info.Keys, i * IntPtr.Size));
                var value = Marshal.PtrToStringUni(Marshal.ReadIntPtr(info.Values, i * IntPtr.Size));
                if (key is not null) txt[key] = value ?? "";
            }
            return new(Name, _type, new IPAddress(address).ToString(), info.Port, txt);
        }

        // DNS_RECORDW x64: pNext 0, pName 8, wType 16, wDataLength 18, Flags 20,
        // dwTtl 24, dwReserved 28, Data 32. Data: A bytes at 32; PTR pNameHost
        // at 32; TXT dwStringCount at 32 + inline PWSTR pStringArray[] at 40;
        // SRV pNameTarget at 32 + wPriority 40, wWeight 42, wPort 44. Malformed
        // records are skipped without throwing into the reverse P/Invoke;
        // strings are copied before the callback returns and Browse frees the
        // native list exactly once.
        private static DnsBrowseFrame ParseBrowseFrame(IntPtr records, string serviceType)
        {
            var frame = new DnsBrowseFrame();
            var canonicalType = CanonicalDnsName(serviceType);
            if (canonicalType is null) return frame;
            var suffix = "." + canonicalType;
            var visited = new HashSet<IntPtr>();
            for (var item = records; item != IntPtr.Zero && visited.Count < DnsBrowseLimits.MaximumNativeRecords && visited.Add(item); item = Marshal.ReadIntPtr(item))
            {
                var type = unchecked((ushort)Marshal.ReadInt16(item, 16));
                var dataLength = unchecked((ushort)Marshal.ReadInt16(item, 18));
                var ttl = unchecked((uint)Marshal.ReadInt32(item, 24));
                switch (type)
                {
                    case 1:
                    {
                        if (dataLength < 4) continue;
                        var owner = ReadName(Marshal.ReadIntPtr(item, 8));
                        if (owner is null) continue;
                        if (ttl == 0)
                        {
                            frame.Addresses.Add(new(owner.Canonical, null, ttl));
                            continue;
                        }
                        var bytes = new byte[4];
                        Marshal.Copy(IntPtr.Add(item, 32), bytes, 0, bytes.Length);
                        frame.Addresses.Add(new(owner.Canonical, new IPAddress(bytes).ToString(), ttl));
                        continue;
                    }
                    case 12:
                    {
                        if (dataLength < 8) continue;
                        var target = ReadName(Marshal.ReadIntPtr(item, 32));
                        if (target is null) continue;
                        if (target.Canonical.Length <= suffix.Length
                            || !target.Canonical.EndsWith(suffix, StringComparison.OrdinalIgnoreCase)) continue;
                        frame.Ptrs.Add(new(target.Original, ttl));
                        continue;
                    }
                    case 16:
                    {
                        var owner = ReadName(Marshal.ReadIntPtr(item, 8));
                        if (owner is null) continue;
                        if (!TryReadTxt(item, dataLength, out var txt)) continue;
                        frame.Txts.Add(new(owner.Canonical, ttl == 0 ? null : txt, ttl));
                        continue;
                    }
                    case 33:
                    {
                        if (dataLength < 16) continue;
                        var owner = ReadName(Marshal.ReadIntPtr(item, 8));
                        if (owner is null) continue;
                        var target = ReadName(Marshal.ReadIntPtr(item, 32));
                        if (target is null) continue;
                        var priority = unchecked((ushort)Marshal.ReadInt16(item, 40));
                        var weight = unchecked((ushort)Marshal.ReadInt16(item, 42));
                        var port = unchecked((ushort)Marshal.ReadInt16(item, 44));
                        if (port == 0) continue;
                        frame.Srvs.Add(new(owner.Canonical, target.Canonical, priority, weight, port, ttl));
                        continue;
                    }
                }
            }
            return frame;
        }

        private static string? ReadBoundedUtf16(IntPtr pointer, int maxCodeUnits)
        {
            if (pointer == IntPtr.Zero) return null;
            for (var index = 0; index <= maxCodeUnits; ++index)
            {
                if (Marshal.ReadInt16(pointer, index * 2) == 0)
                    return index == 0 ? "" : Marshal.PtrToStringUni(pointer, index) ?? "";
            }
            return null;
        }

        private static bool IsWellFormedUtf16(string value)
        {
            for (var index = 0; index < value.Length; ++index)
            {
                var ch = value[index];
                if (char.IsHighSurrogate(ch))
                {
                    if (index + 1 >= value.Length || !char.IsLowSurrogate(value[index + 1])) return false;
                    ++index;
                }
                else if (char.IsLowSurrogate(ch)) return false;
            }
            return true;
        }

        private static string? CanonicalDnsName(string? value)
        {
            if (string.IsNullOrEmpty(value) || value.Length > DnsBrowseLimits.MaximumNameCodeUnits
                || value.Contains('\0') || !IsWellFormedUtf16(value)) return null;
            var canonical = value.TrimEnd('.');
            return canonical.Length == 0 ? null : canonical;
        }

        private static DnsName? ReadName(IntPtr pointer)
        {
            var text = ReadBoundedUtf16(pointer, DnsBrowseLimits.MaximumNameCodeUnits);
            if (string.IsNullOrEmpty(text) || !IsWellFormedUtf16(text)) return null;
            var canonical = CanonicalDnsName(text);
            return canonical is null ? null : new DnsName(text, canonical);
        }

        private static bool TryReadTxt(IntPtr item, int dataLength, out IReadOnlyDictionary<string, string> txt)
        {
            txt = null!;
            // DNS_TXT_DATAW: dwStringCount followed by the inline pStringArray[]
            // after x64 pointer alignment (8 bytes before the first PWSTR).
            if (dataLength < 8) return false;
            var count = unchecked((uint)Marshal.ReadInt32(item, 32));
            if (count > DnsBrowseLimits.MaximumTxtPairs) return false;
            if (count > 0 && 8L + (long)count * IntPtr.Size > dataLength) return false;
            var values = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            var total = 0;
            for (var index = 0; index < (int)count; ++index)
            {
                var pointer = Marshal.ReadIntPtr(item, 40 + index * IntPtr.Size);
                if (pointer == IntPtr.Zero) return false;
                var entry = ReadBoundedUtf16(pointer, DnsBrowseLimits.MaximumTxtStringCodeUnits);
                if (entry is null || entry.Length > DnsBrowseLimits.MaximumTxtStringCodeUnits
                    || entry.Contains('\0') || !IsWellFormedUtf16(entry)) return false;
                if (entry.Length == 0) continue;
                total += entry.Length;
                if (total > DnsBrowseLimits.MaximumTxtTotalCodeUnits) return false;
                var separator = entry.IndexOf('=');
                var key = separator < 0 ? entry : entry[..separator];
                var value = separator < 0 ? "" : entry[(separator + 1)..];
                if (key.Length == 0 || key.Length > DnsBrowseLimits.MaximumTxtStringCodeUnits
                    || value.Length > DnsBrowseLimits.MaximumTxtStringCodeUnits) return false;
                values.TryAdd(key, value);
            }
            txt = values;
            return true;
        }

        private void ExpireBrowseComponents(TimeSpan now)
        {
            // The coordinator also expires published records on its maintenance
            // tick. Prune before every merge so a later PTR cannot resurrect
            // expired components or let abandoned names exhaust the cache.
            foreach (var (name, state) in _browseInstances)
            {
                if (state.AdvertisementExpires <= now)
                {
                    state.AdvertisedName = null;
                    state.LastResolved = null;
                }
                if (state.Srv is { } srv && srv.Expires <= now) SetInstanceSrv(name, state, null);
                if (state.TxtExpires <= now) state.Txt = null;
                if (state.AdvertisedName is null && state.Srv is null && state.Txt is null)
                    _browseInstances.Remove(name);
            }
            foreach (var (target, address) in _browseAddresses)
                if (address.Expires <= now) _browseAddresses.Remove(target);
        }

        private IReadOnlyList<DnsAnnouncement> MergeBrowseFrame(DnsBrowseFrame frame)
        {
            var now = _clock.GetElapsedTime(_origin);
            TimeSpan Expires(uint ttl) => now + TimeSpan.FromSeconds(Math.Min(ttl, 86400u));
            ExpireBrowseComponents(now);
            var affected = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            foreach (var group in frame.Srvs.GroupBy(entry => entry.Owner, StringComparer.OrdinalIgnoreCase))
            {
                DnsSrvEntry? best = null;
                foreach (var entry in group)
                {
                    if (entry.Ttl == 0) continue;
                    if (best is null || RankSrv(entry, best) < 0) best = entry;
                }
                if (best is not null)
                {
                    var state = GetOrAddInstance(group.Key, null);
                    if (state is null) continue;
                    SetInstanceSrv(group.Key, state, new BrowseSrv(best.CanonicalTarget, best.Port, Expires(best.Ttl)));
                    affected.Add(group.Key);
                }
                else if (group.Any(entry => entry.Ttl == 0) && _browseInstances.TryGetValue(group.Key, out var cleared))
                {
                    SetInstanceSrv(group.Key, cleared, null);
                    affected.Add(group.Key);
                }
            }
            foreach (var entry in frame.Txts)
            {
                if (entry.Txt is null)
                {
                    if (!_browseInstances.TryGetValue(entry.Owner, out var cleared)) continue;
                    cleared.Txt = null;
                    affected.Add(entry.Owner);
                    continue;
                }
                var state = GetOrAddInstance(entry.Owner, null);
                if (state is null) continue;
                state.Txt = entry.Txt;
                state.TxtExpires = Expires(entry.Ttl);
                affected.Add(entry.Owner);
            }
            foreach (var group in frame.Addresses.GroupBy(entry => entry.Owner, StringComparer.OrdinalIgnoreCase))
            {
                if (group.FirstOrDefault(entry => entry.Address is not null) is { Address: { } address } selected)
                {
                    if (_browseAddresses.ContainsKey(group.Key) || _browseAddresses.Count < DnsBrowseLimits.MaximumBrowseAddresses)
                        _browseAddresses[group.Key] = new BrowseAddress(address, Expires(selected.Ttl));
                }
                else _browseAddresses.Remove(group.Key);
                if (_targetInstances.TryGetValue(group.Key, out var owners))
                    foreach (var owner in owners)
                        affected.Add(owner);
            }

            var results = new List<DnsAnnouncement>();
            var ptrInstances = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            foreach (var ptr in frame.Ptrs)
            {
                var canonical = CanonicalDnsName(ptr.Name);
                if (canonical is null) continue;
                ptrInstances.Add(canonical);
                if (ptr.Ttl == 0)
                {
                    if (_browseInstances.Remove(canonical, out var removed))
                        ForgetInstanceSrv(canonical, removed);
                    results.Add(new DnsAnnouncement(ptr.Name, 0));
                    continue;
                }
                var state = GetOrAddInstance(canonical, ptr.Name);
                if (state is null)
                {
                    results.Add(new DnsAnnouncement(ptr.Name, ptr.Ttl));
                    continue;
                }
                state.AdvertisedName = ptr.Name;
                state.AdvertisementExpires = Expires(ptr.Ttl);
                state.LastResolved = TrySynthesize(state, ptr.Name, out var expires);
                state.LastExpires = expires;
                results.Add(new DnsAnnouncement(ptr.Name, ptr.Ttl, state.LastResolved)
                {
                    RecordLifetime = state.LastResolved is null ? null : expires - now
                });
            }
            foreach (var owner in affected.OrderBy(key => key, StringComparer.Ordinal))
            {
                if (ptrInstances.Contains(owner)) continue;
                if (!_browseInstances.TryGetValue(owner, out var state) || state.AdvertisedName is null) continue;
                var record = TrySynthesize(state, state.AdvertisedName, out var expires);
                if (record is null)
                {
                    if (state.LastResolved is null) continue;
                    state.LastResolved = null;
                    results.Add(new DnsAnnouncement(state.AdvertisedName, 0, null, AdvertisementUpdate: false));
                    continue;
                }
                if (state.LastExpires == expires && RecordsEqual(record, state.LastResolved)) continue;
                state.LastResolved = record;
                state.LastExpires = expires;
                results.Add(new DnsAnnouncement(state.AdvertisedName, 0, record, AdvertisementUpdate: false)
                {
                    RecordLifetime = expires - now
                });
            }
            return results;
        }

        private static int RankSrv(DnsSrvEntry left, DnsSrvEntry right)
        {
            var rank = left.Priority.CompareTo(right.Priority);
            if (rank != 0) return rank;
            rank = right.Weight.CompareTo(left.Weight);
            if (rank != 0) return rank;
            rank = string.CompareOrdinal(left.CanonicalTarget, right.CanonicalTarget);
            return rank != 0 ? rank : left.Port.CompareTo(right.Port);
        }

        private BrowseInstanceState? GetOrAddInstance(string canonical, string? advertisedName)
        {
            if (_browseInstances.TryGetValue(canonical, out var existing)) return existing;
            if (_browseInstances.Count >= DnsBrowseLimits.MaximumBrowseInstances) return null;
            var state = new BrowseInstanceState(advertisedName);
            _browseInstances[canonical] = state;
            return state;
        }

        private void SetInstanceSrv(string canonical, BrowseInstanceState state, BrowseSrv? srv)
        {
            ForgetInstanceSrv(canonical, state);
            state.Srv = srv;
            if (srv is null) return;
            if (!_targetInstances.TryGetValue(srv.CanonicalTarget, out var owners))
                _targetInstances[srv.CanonicalTarget] = owners = new(StringComparer.OrdinalIgnoreCase);
            owners.Add(canonical);
        }

        private void ForgetInstanceSrv(string canonical, BrowseInstanceState state)
        {
            if (state.Srv is not { } previous) return;
            if (_targetInstances.TryGetValue(previous.CanonicalTarget, out var owners))
            {
                owners.Remove(canonical);
                if (owners.Count == 0) _targetInstances.Remove(previous.CanonicalTarget);
            }
        }

        private void ClearBrowseState()
        {
            _browseInstances.Clear();
            _targetInstances.Clear();
            _browseAddresses.Clear();
        }

        private ServiceRecord? TrySynthesize(BrowseInstanceState state, string instanceName, out TimeSpan expires)
        {
            expires = default;
            if (state.Srv is not { } srv || state.Txt is not { } txt) return null;
            if (!_browseAddresses.TryGetValue(srv.CanonicalTarget, out var address)) return null;
            expires = srv.Expires < state.TxtExpires ? srv.Expires : state.TxtExpires;
            if (address.Expires < expires) expires = address.Expires;
            return new ServiceRecord(instanceName, _type, address.Address, srv.Port, txt);
        }

        private static bool RecordsEqual(ServiceRecord? left, ServiceRecord? right)
        {
            if (ReferenceEquals(left, right)) return true;
            if (left is null || right is null) return false;
            return left.Instance == right.Instance && left.ServiceType == right.ServiceType
                && left.Address == right.Address && left.Port == right.Port
                && left.Txt.Count == right.Txt.Count
                && left.Txt.All(pair => right.Txt.TryGetValue(pair.Key, out var value) && pair.Value == value);
        }

        private sealed record DnsName(string Original, string Canonical);
        private sealed record DnsPtrEntry(string Name, uint Ttl);
        private sealed record DnsSrvEntry(string Owner, string CanonicalTarget, ushort Priority, ushort Weight, ushort Port, uint Ttl);
        private sealed record DnsTxtEntry(string Owner, IReadOnlyDictionary<string, string>? Txt, uint Ttl);
        private sealed record DnsAddressEntry(string Owner, string? Address, uint Ttl);
        private sealed class DnsBrowseFrame
        {
            public List<DnsPtrEntry> Ptrs { get; } = [];
            public List<DnsSrvEntry> Srvs { get; } = [];
            public List<DnsTxtEntry> Txts { get; } = [];
            public List<DnsAddressEntry> Addresses { get; } = [];
        }
        private sealed class BrowseInstanceState(string? advertisedName)
        {
            public string? AdvertisedName { get; set; } = advertisedName;
            public TimeSpan AdvertisementExpires { get; set; }
            public TimeSpan TxtExpires { get; set; }
            public TimeSpan LastExpires { get; set; }
            public BrowseSrv? Srv { get; set; }
            public IReadOnlyDictionary<string, string>? Txt { get; set; }
            public ServiceRecord? LastResolved { get; set; }
        }
        private sealed record BrowseSrv(string CanonicalTarget, ushort Port, TimeSpan Expires);
        private sealed record BrowseAddress(string Address, TimeSpan Expires);

        private void ExitCallback()
        {
            Action? settled; bool queue;
            lock (_gate)
            {
                --_activeCallbacks; settled = ReleaseIfSafe(); queue = ScheduleIfReady();
            }
            Notify(settled);
            // ExitCallback is still inside the reverse P/Invoke. Always use a
            // worker here, even though the managed callback frame is finished.
            if (queue) QueueCancellation();
        }

        private Action? ReleaseIfSafe()
        {
            if (_released || !_terminal || _activeCalls != 0 || _activeCallbacks != 0) return null;
            _released = true; _browse = null; _resolve = null;
            ClearBrowseState();
            FreeInputs(); Owners.TryRemove(Token, out _); DnsServiceOwnership.Release(); Interlocked.Increment(ref _releasedOwners);
            var handlers = Settled; Settled = null; CancellationFailed = null; CallbackFailed = null;
            return handlers;
        }

        internal void SettleQuiescentTestBoundary()
        {
            Action? settled;
            lock (_gate)
            {
                if (_activeCalls != 0 || _activeCallbacks != 0 || _cancelScheduled)
                    throw new InvalidOperationException("The fake DNS boundary still has an active or queued frame.");
                _terminal = true; settled = ReleaseIfSafe();
            }
            Notify(settled);
        }

        private void FreeInputs() { Free(ref _name); Free(ref _request); Free(ref _cancel); }
        private static IntPtr Allocate(int size)
        {
            var result = Marshal.AllocHGlobal(size); Interlocked.Increment(ref _allocatedBuffers); return result;
        }
        private static void Free(ref IntPtr pointer)
        {
            if (pointer == IntPtr.Zero) return;
            Marshal.FreeHGlobal(pointer); pointer = IntPtr.Zero; Interlocked.Decrement(ref _allocatedBuffers);
        }
        private static void Notify(Action? settled)
        {
            if (settled is null) return;
            foreach (Action callback in settled.GetInvocationList())
                try { callback(); }
                catch (Exception error) { TraceFailure("DNS-SD settlement callback", error); }
        }
        private static void NotifyFailure(Action<string>? failed, string? message)
        {
            if (failed is null || message is null) return;
            foreach (Action<string> callback in failed.GetInvocationList())
                try { callback(message); }
                catch (Exception error) { TraceFailure("DNS-SD failure observer", error); }
        }
    }

    private static void TraceFailure(string context, Exception error)
    {
        try { System.Diagnostics.Trace.TraceError("{0}: {1}", context, DiagnosticText.Protect(error.Message)); }
        catch { } // Even a custom Trace listener must not escape a reverse P/Invoke.
    }

    // DNS-SD pages do not promise callback quiescence when Cancel returns. Retain
    // all three input buffers after successful Cancel. Browse has a documented
    // final1223 callback; pending resolve has no documented quiescence signal,
    // so its retired owner remains bounded and rooted until process exit.
    // https://learn.microsoft.com/windows/win32/api/windns/nf-windns-dnsserviceresolvecancel
    // https://learn.microsoft.com/windows/win32/api/windns/nf-windns-dnsservicebrowsecancel
    [StructLayout(LayoutKind.Sequential)]
    internal struct NativeServiceRequest
    {
        public uint Version, InterfaceIndex;
        public IntPtr QueryName, Callback, Context;
    }
    [StructLayout(LayoutKind.Sequential)]
    internal struct NativeServiceInstance
    {
        public IntPtr InstanceName, HostName, Ipv4, Ipv6;
        public ushort Port, Priority, Weight;
        public uint Count;
        public IntPtr Keys, Values;
        public uint InterfaceIndex;
    }

    private sealed class WindowsCalls : INativeDnsCalls
    {
        public static readonly WindowsCalls Instance = new();
        public uint StartResolve(IntPtr request, IntPtr cancel) => unchecked((uint)DnsServiceResolve(request, cancel));
        public uint StartBrowse(IntPtr request, IntPtr cancel) => unchecked((uint)DnsServiceBrowse(request, cancel));
        public uint CancelResolve(IntPtr cancel) => unchecked((uint)DnsServiceResolveCancel(cancel));
        public uint CancelBrowse(IntPtr cancel) => unchecked((uint)DnsServiceBrowseCancel(cancel));
        public void FreeInstance(IntPtr instance) => DnsServiceFreeInstance(instance);
        public void FreeRecords(IntPtr records) => DnsRecordListFree(records, 1);
        [DllImport("dnsapi.dll")] private static extern int DnsServiceBrowse(IntPtr request, IntPtr cancel);
        [DllImport("dnsapi.dll")] private static extern int DnsServiceResolve(IntPtr request, IntPtr cancel);
        [DllImport("dnsapi.dll")] private static extern int DnsServiceBrowseCancel(IntPtr cancel);
        [DllImport("dnsapi.dll")] private static extern int DnsServiceResolveCancel(IntPtr cancel);
        [DllImport("dnsapi.dll")] private static extern void DnsRecordListFree(IntPtr records, int freeType);
        [DllImport("dnsapi.dll")] private static extern void DnsServiceFreeInstance(IntPtr instance);
    }
}
