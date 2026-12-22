using System.Text.Json;
using System.Text.Json.Serialization;
namespace AirFlash.Core;

public sealed record MemberTransportMetrics(string Host, long? PacketsSent, long? SendErrors, long? SyncErrors,
    long? RetransmitRequests, long? RetransmitsSent, long? RetransmitMissing, long? RetransmitExpired,
    long? RetransmitQueueDrops, long? RetransmitSendErrors, double? FeedbackRttMs, long? FeedbackFailures,
    bool? FeedbackDelayed, long? EventMessages, double? ReceiverLatencyMs, bool? ReceiverLatencyEstimated)
{
    /// <summary>Anonymous identifier used by this playback's retained counter changes.</summary>
    public long? HistoryMemberId { get; init; }
    public long? FeedbackSuccesses { get; init; }
    public bool? FeedbackDegraded { get; init; }
    public bool? PtpReady { get; init; }
    public bool? PtpRequired { get; init; }
    /// Receiver-to-local PTP offset. Logged every minute so a drifting or
    /// jittering path can be told apart from a sender-side scheduling problem.
    public double? PtpOffsetNs { get; init; }
    public double? PtpRoundTripUs { get; init; }
    public double? PtpJitterUs { get; init; }
    public long? PtpLastExchangeAgeMs { get; init; }
    public static MemberTransportMetrics Parse(JsonElement member)
    {
        var media = member.TryGetProperty("media", out var m) && m.ValueKind == JsonValueKind.Object ? m : JsonSerializer.SerializeToElement(new { });
        var health = member.TryGetProperty("health", out var h) && h.ValueKind == JsonValueKind.Object ? h : JsonSerializer.SerializeToElement(new { });
        return new MemberTransportMetrics(member.Text("host", "—"), media.Integer("packets_sent"), media.Integer("media_send_errors"), media.Integer("sync_send_errors"),
            media.Integer("retransmit_requests"), media.Integer("retransmits_sent"), media.Integer("retransmit_missing"), media.Integer("retransmit_expired"),
            media.Integer("retransmit_queue_drops"), media.Integer("retransmit_send_errors"), health.Number("feedback_rtt_ms"), health.Integer("feedback_failures"),
            health.Boolean("feedback_delayed"), health.Integer("event_messages"), media.Number("receiver_latency_ms"), media.Boolean("receiver_latency_estimated"))
            {
                FeedbackSuccesses = health.Integer("feedback_successes"), FeedbackDegraded = health.Boolean("feedback_degraded"),
                PtpReady = member.Boolean("ptp_ready"), PtpRequired = member.Boolean("ptp_required"),
                PtpOffsetNs = member.Number("ptp_offset_ns"), PtpRoundTripUs = member.Number("ptp_round_trip_us"),
                PtpJitterUs = member.Number("ptp_jitter_us"), PtpLastExchangeAgeMs = member.Integer("ptp_last_exchange_age_ms")
            };
    }
}
public sealed record TransportMetrics(double? SessionUptimeMs, long? SenderLateRecoveries, long? SkippedPackets, double? MaxSendLatenessUs, IReadOnlyList<MemberTransportMetrics> Members, double? LatenessP50Ms = null, double? LatenessP99Ms = null, double? IntervalLatenessP99Ms = null,
    long? SessionEpoch = null, long? UnderrunsActive = null, long? UnderrunsIdle = null, LatencyRuntime? Latency = null)
{
    public ulong? TimelineGapFilled { get; init; }
    public ulong? TimelineReanchored { get; init; }
    // The sender reports the last shift, not a running total. Zero before the first shift is a placeholder.
    public long? TimelineReanchorShiftUs { get; init; }
    public ulong? EventsDropped { get; init; }
    public ulong? InputDrops { get; init; }
    public ulong? CaptureGlitches { get; init; }

    public static TransportMetrics Parse(JsonElement item)
    {
        var lateness = item.TryGetProperty("lateness", out var histogram) && histogram.ValueKind == JsonValueKind.Object ? histogram : default;
        var shifts = item.Unsigned("timeline_reanchored");
        return new(item.Number("session_uptime_ms"), item.Integer("sender_late_recoveries"), item.Integer("skipped_packets"),
            item.Number("max_send_lateness_us") is double peak and >= 0 && double.IsFinite(peak) ? peak : null,
            item.TryGetProperty("members", out var members) && members.ValueKind == JsonValueKind.Array ? members.EnumerateArray().Select(MemberTransportMetrics.Parse).ToArray() : [],
            lateness.ValueKind == JsonValueKind.Object ? lateness.Number("p50_ms") : null,
            lateness.ValueKind == JsonValueKind.Object ? lateness.Number("p99_ms") : null,
            item.TryGetProperty("lateness_interval", out var interval) && interval.ValueKind == JsonValueKind.Object ? interval.Number("p99_ms") : null,
            item.Integer("session_epoch"), item.Integer("underruns_active"), item.Integer("underruns_idle"), LatencyRuntime.Parse(item))
        {
            TimelineGapFilled = item.Unsigned("timeline_gap_filled"),
            TimelineReanchored = shifts,
            TimelineReanchorShiftUs = shifts > 0 && item.Integer("timeline_reanchor_shift_us") is long shift and >= 0 ? shift : null,
            EventsDropped = item.Unsigned("events_dropped"),
            InputDrops = item.Unsigned("input_drops"),
            CaptureGlitches = item.Unsigned("capture_glitches")
        };
    }
}
public sealed record EngineNotice(string Code, string Host, string Channel, string Message, bool? Retryable = null, string? Reason = null)
{
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public DateTimeOffset? ReceivedAt { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public double? LateMs { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public double? ShiftMs { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public bool? Recovered { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public ulong? StatusFlags { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public string? StatusFlagsState { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public string? Outcome { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public long? Round { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public bool? AutomaticRecoveryAllowed { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public IReadOnlyList<string>? Signals { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public string? FaultCode { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public string? ProbeError { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public long? ElapsedMs { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public int? ProcessExitCode { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public int? Receivers { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public IReadOnlyList<string>? Probes { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public string? Verdict { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public string? Gateway { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public bool? GatewayProbed { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public long? AllFailedForMs { get; init; }

    public static EngineNotice Parse(JsonElement item)
    {
        var reason = item.Text("reason");
        var outcome = item.Text("outcome");
        var faultCode = item.Text("fault_code");
        var statusFlagsState = item.Text("status_flags_state");
        var probeError = item.Text("probe_error");
        var verdict = item.Text("verdict");
        var gateway = item.Text("gateway");
        var code = item.Text("code", "engine_error");
        var channel = item.Text("channel");
        double? ShiftTiming(string key) => channel == "scheduler" && code == "timeline_reanchored"
            && item.Number(key) is double value and >= 0 && double.IsFinite(value) ? value : null;
        return new(code, item.Text("host"), channel, item.Text("message", L.Get("Audio engine error.")), item.Boolean("retryable"), string.IsNullOrEmpty(reason) ? null : reason)
        {
            LateMs = ShiftTiming("late_ms"),
            ShiftMs = ShiftTiming("shift_ms"),
            Recovered = item.Boolean("recovered"),
            StatusFlags = item.Unsigned("status_flags"),
            StatusFlagsState = string.IsNullOrEmpty(statusFlagsState) ? null : statusFlagsState,
            Outcome = string.IsNullOrEmpty(outcome) ? null : outcome,
            Round = item.Integer("round"),
            AutomaticRecoveryAllowed = item.Boolean("automatic_recovery_allowed"),
            Signals = item.TryGetProperty("signals", out var signals) && signals.ValueKind == JsonValueKind.Array
                ? signals.EnumerateArray().Where(signal => signal.ValueKind == JsonValueKind.String).Select(signal => signal.GetString()!).ToArray()
                : null,
            FaultCode = string.IsNullOrEmpty(faultCode) ? null : faultCode,
            ProbeError = string.IsNullOrEmpty(probeError) ? null : probeError,
            ElapsedMs = item.Integer("elapsed_ms"),
            Receivers = item.Integer("receivers") is long receivers and >= 0 and <= int.MaxValue ? (int)receivers : null,
            Probes = item.TryGetProperty("probes", out var probes) && probes.ValueKind == JsonValueKind.Array
                ? probes.EnumerateArray().Where(probe => probe.ValueKind == JsonValueKind.String).Select(probe => probe.GetString()!).ToArray()
                : null,
            Verdict = string.IsNullOrEmpty(verdict) ? null : verdict,
            Gateway = string.IsNullOrEmpty(gateway) ? null : gateway,
            GatewayProbed = item.Boolean("gateway_probed"),
            AllFailedForMs = item.Integer("all_failed_for_ms")
        };
    }
    public string Detail => string.Join(" · ", new[] { Message, Host, Channel, Code }.Where(s => !string.IsNullOrWhiteSpace(s)));
}
public sealed record PlaybackDiagnostics(long ReconnectCount = 0, EngineNotice? LastFault = null, StreamMetrics? CaptureBeforeFault = null,
    TransportMetrics? TransportBeforeFault = null, TransportMetrics? Transport = null, IReadOnlyList<EngineNotice>? Warnings = null,
    IReadOnlyList<JsonElement>? Negotiated = null, JsonElement? ClockStatus = null, JsonElement? SchedulerStatus = null)
{
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public StreamMetrics? Capture { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public int? StreamRate { get; init; }
    public IReadOnlyList<PlaybackCounterDelta>? CounterDeltaHistory { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public IReadOnlyList<EngineNotice>? WarningHistory { get; init; }
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] public IReadOnlyList<JsonElement>? PeerInfo { get; init; }

    // Build the key when diagnostics are serialized. An observation survives
    // its receiver leaving, and its host expires with the last retained delta.
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public IReadOnlyDictionary<long, string>? CounterHistoryMembers
    {
        get
        {
            Dictionary<long, string>? hosts = null;
            foreach (var interval in CounterDeltaHistory ?? [])
                foreach (var member in interval.Members ?? [])
                    if (member.ObservedHost is { } host)
                        (hosts ??= [])[member.Member] = host;
            return hosts;
        }
    }
}

public sealed record PlaybackCounterDelta(DateTimeOffset ReceivedAt, int Attempt, long? SessionEpoch,
    string Source, IReadOnlyDictionary<string, ulong>? Counters, IReadOnlyList<MemberCounterDelta>? Members = null);

public sealed record MemberCounterDelta(long Member, IReadOnlyDictionary<string, ulong> Counters)
{
    internal string? ObservedHost { get; init; }
}
