using System.Globalization;
using System.Text.Json;
using System.Text.RegularExpressions;
namespace AirFlash.Core;

/// <summary>
/// Collects a diagnostic bundle that can be attached to an issue without leaking
/// the user's network or file system.
/// </summary>
/// <remarks>
/// The engine already redacts its own snapshot: hosts and paths become stable
/// pseudonyms and credential-looking fields are dropped. This class adds the parts
/// only the desktop knows — app version and runtime information — and writes one
/// JSON file. Raw application logs are not part of the export.
/// </remarks>
public static class DiagnosticExport
{
    private static readonly JsonSerializerOptions MeasurementOptions = new() { PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower };
    private static readonly Regex MacPair = new(@"\b(?:[0-9A-Fa-f]{2}[:-]){5}[0-9A-Fa-f]{2}\b", RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex MacBare = new(@"\b[0-9A-Fa-f]{12}\b", RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex Ipv4Mapped = new(@"(?i)(?<![0-9A-Fa-f:])::ffff:(?:25[0-5]|2[0-4]\d|1?\d?\d)(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){3}\b", RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex Ipv6Compressed = new(@"(?<![0-9A-Fa-f:])(?:[0-9A-Fa-f]{1,4})?::(?:[0-9A-Fa-f]{1,4}(?::[0-9A-Fa-f]{1,4}){0,5})?(?![0-9A-Fa-f:])(?:%[0-9A-Za-z_.-]+)?", RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex Ipv6Expanded = new(@"(?<![0-9A-Fa-f:])[0-9A-Fa-f]{0,4}(?::[0-9A-Fa-f]{0,4}){3,7}(?![0-9A-Fa-f:])(?:%[0-9A-Za-z_.-]+)?", RegexOptions.Compiled | RegexOptions.CultureInvariant);
    private static readonly Regex Ipv4 = new(@"\b(?:25[0-5]|2[0-4]\d|1?\d?\d)(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){3}\b", RegexOptions.Compiled | RegexOptions.CultureInvariant);

    /// <summary>Request a redacted snapshot of the current stream. After playback
    /// stops, return the last accepted snapshot if available. Returns null when
    /// the controller has no snapshot for the request.</summary>
    public static Task<JsonElement?> SnapshotAsync(SessionController controller, CancellationToken cancellation = default)
    {
        ArgumentNullException.ThrowIfNull(controller);
        return controller.DiagnosticSnapshotAsync(cancellation);
    }

    /// <summary>Capture the current summary together with its frozen counter history.</summary>
    public static Task<DiagnosticCapture> CaptureAsync(SessionController controller, CancellationToken cancellation = default)
    {
        ArgumentNullException.ThrowIfNull(controller);
        return controller.CaptureDiagnosticsAsync(cancellation);
    }

    internal static string RedactDiagnosticsForLog(PlaybackDiagnostics diagnostics)
    {
        using var stream = new MemoryStream();
        using (var writer = new Utf8JsonWriter(stream)) WritePlaybackDiagnostics(writer, diagnostics);
        return System.Text.Encoding.UTF8.GetString(stream.ToArray());
    }

    internal static string RedactJsonForLog(JsonElement value, params string?[] identities)
    {
        var tokens = new IdentityTokens();
        foreach (var identity in identities) tokens.Token(identity);
        try
        {
            CollectLogIdentities(value, tokens);
            return DiagnosticText.ProtectJson(value, text => SanitizeMessage(text, tokens)!);
        }
        catch (InvalidOperationException)
        {
            // JsonElement decodes property names and string values lazily.
            // A malformed surrogate must not abort the playback reader.
            return "\"[redacted]\"";
        }
    }

    internal static string RedactTextForLog(string? text, params string?[] identities)
    {
        if (text is null) return "";
        var tokens = new IdentityTokens();
        foreach (var identity in identities) tokens.Token(identity);
        return SanitizeMessage(text, tokens) ?? "";
    }

    private static void CollectLogIdentities(JsonElement value, IdentityTokens tokens)
    {
        if (value.ValueKind == JsonValueKind.Object)
        {
            foreach (var property in value.EnumerateObject())
            {
                if (property.Value.ValueKind == JsonValueKind.String
                    && property.Name is "host" or "ip" or "address" or "local_address" or "receiver_id" or "device_id" or "peer" or "member")
                    tokens.Token(property.Value.GetString());
                CollectLogIdentities(property.Value, tokens);
            }
        }
        else if (value.ValueKind == JsonValueKind.Array)
            foreach (var item in value.EnumerateArray()) CollectLogIdentities(item, tokens);
    }

    public static async Task<string> ComposeAsync(string appVersion, string engineVersion, SessionController controller,
        CancellationToken cancellation = default)
    {
        var capture = await CaptureAsync(controller, cancellation).ConfigureAwait(false);
        return Compose(appVersion, engineVersion, capture.Summary, capture.CounterHistory, null, capture.Diagnostics);
    }

    /// <summary>Build a bundle from runtime information and a redacted snapshot.</summary>
    public static string Compose(string appVersion, string engineVersion, JsonElement? snapshot)
        => Compose(appVersion, engineVersion, snapshot, null, null);

    /// <summary>Build a bundle from runtime information, a redacted snapshot, and
    /// optional recent numeric counter changes.</summary>
    public static string Compose(string appVersion, string engineVersion, JsonElement? snapshot,
        IReadOnlyList<PlaybackCounterDelta>? counterHistory = null, DiscoveryDiagnosticsSnapshot? discovery = null)
        => Compose(appVersion, engineVersion, snapshot, counterHistory, discovery, null);

    /// <summary>Build a bundle that also carries a redacted projection of the
    /// desktop's playback diagnostics when one is available.</summary>
    public static string Compose(string appVersion, string engineVersion, JsonElement? snapshot,
        IReadOnlyList<PlaybackCounterDelta>? counterHistory,
        DiscoveryDiagnosticsSnapshot? discovery,
        PlaybackDiagnostics? diagnostics)
    {
        using var buffer = new MemoryStream();
        using (var writer = new Utf8JsonWriter(buffer, new JsonWriterOptions { Indented = true }))
        {
            writer.WriteStartObject();
            writer.WriteString("generated_at", DateTimeOffset.UtcNow.ToString("O"));
            writer.WriteString("app_version", appVersion);
            writer.WriteString("engine_version", engineVersion);
            writer.WriteString("os", Environment.OSVersion.VersionString);
            writer.WriteBoolean("os_64bit", Environment.Is64BitOperatingSystem);
            writer.WriteNumber("processor_count", Environment.ProcessorCount);
            if (snapshot is { } session) { writer.WritePropertyName("session"); session.WriteTo(writer); }
            if (counterHistory is not null)
            {
                writer.WriteStartArray("counter_delta_history");
                foreach (var report in counterHistory.TakeLast(PlaybackCounterHistory.Capacity))
                {
                    if (report.Source is not ("capture_metrics" or "transport_metrics")) continue;
                    var counters = SelectCounters(report.Counters, report.Source == "capture_metrics"
                        ? ["underrun_packets", "padded_frames", "fully_padded_packets", "dropped_frames", "playback_dropped_frames",
                            "outside_playback_dropped_frames", "overflow_events", "discontinuities", "discontinuities_ignored",
                            "scheduled_silence_frames", "slips", "rebinds", "silent_probes", "rebind_storms"]
                        : ["sender_late_recoveries", "skipped_packets", "timeline_gap_filled", "timeline_reanchored", "events_dropped", "input_drops",
                            "capture_glitches", "underruns_active", "underruns_idle"]);
                    // IDs can increase as members leave and rejoin. Bound the number in each report.
                    var members = report.Source == "transport_metrics" ? report.Members?
                        .Where(member => member.Member > 0)
                        .Select(member => new { member = member.Member, counters = SelectCounters(member.Counters,
                            ["retransmit_requests", "retransmits_sent", "retransmit_expired", "retransmit_missing",
                                "retransmit_queue_drops", "retransmit_send_errors", "feedback_failures", "media_send_errors", "sync_send_errors"]) })
                        .Where(entry => entry.counters.Count > 0)
                        .DistinctBy(entry => entry.member).Take(PlaybackCounterHistory.MemberCapacity).ToArray() : null;
                    if (counters.Count == 0 && (members is null || members.Length == 0)) continue;
                    JsonSerializer.Serialize(writer, new
                    {
                        received_at = report.ReceivedAt,
                        attempt = report.Attempt,
                        session_epoch = report.SessionEpoch,
                        source = report.Source,
                        counters,
                        members
                    });
                }
                writer.WriteEndArray();
            }
            if (discovery is not null)
            {
                const DiscoveryDemand allowed = DiscoveryDemand.Panel | DiscoveryDemand.Receivers | DiscoveryDemand.Startup | DiscoveryDemand.SoftwareStereo;
                // Treat optional providers as an input boundary. Only typed state
                // and fixed-format pseudonyms enter this shareable export.
                var history = (discovery.History ?? []).TakeLast(DiscoveryDiagnosticsSnapshot.HistoryCapacity)
                    .Where(entry => Enum.IsDefined(entry.Event) && Enum.IsDefined(entry.Reason) && Enum.IsDefined(entry.ServiceType))
                    .Select(entry => entry with
                    {
                        Demand = entry.Demand & allowed,
                        ServiceToken = SafeToken(entry.ServiceToken), DeviceToken = SafeToken(entry.DeviceToken),
                        StereoToken = SafeToken(entry.StereoToken), EndpointToken = SafeToken(entry.EndpointToken)
                    }).ToArray();
                writer.WritePropertyName("discovery");
                JsonSerializer.Serialize(writer, discovery with { Demand = discovery.Demand & allowed, History = history }, AppSettings.JsonOptions);
            }
            if (diagnostics is not null)
            {
                writer.WritePropertyName("playback_diagnostics");
                WritePlaybackDiagnostics(writer, diagnostics);
            }
            writer.WriteEndObject();
        }
        return System.Text.Encoding.UTF8.GetString(buffer.ToArray());
    }

    private static string? SafeToken(string? token) => token is { Length: 64 } && token.All(char.IsAsciiHexDigit) ? token : null;

    private sealed class IdentityTokens
    {
        private readonly Dictionary<string, string> _tokens = new(StringComparer.OrdinalIgnoreCase);
        private readonly List<string> _order = [];
        private (string Raw, string Token)[]? _ordered;
        private int _next;

        public string? Lookup(string? raw)
            => !string.IsNullOrWhiteSpace(raw) && _tokens.TryGetValue(raw, out var token) ? token : null;

        public string? Token(string? raw)
        {
            if (string.IsNullOrWhiteSpace(raw)) return null;
            if (_tokens.TryGetValue(raw, out var existing)) return existing;
            var token = "receiver-" + (++_next).ToString(CultureInfo.InvariantCulture);
            _tokens[raw] = token;
            _order.Add(raw);
            _ordered = null;
            return token;
        }

        public void Alias(string? raw, string token)
        {
            if (string.IsNullOrWhiteSpace(raw) || _tokens.ContainsKey(raw)) return;
            _tokens[raw] = token;
            _order.Add(raw);
            _ordered = null;
        }

        public IEnumerable<(string Raw, string Token)> Ordered => _ordered ??= _order
            .Select(raw => (Raw: raw, Token: _tokens[raw]))
            .OrderByDescending(pair => pair.Raw.Length)
            .ThenBy(pair => pair.Raw, StringComparer.Ordinal)
            .ToArray();
    }

    private static string? LinkIdentity(IdentityTokens tokens, string? host, string? receiverId)
    {
        var primary = string.IsNullOrWhiteSpace(host) ? receiverId : host;
        var token = tokens.Lookup(host) ?? tokens.Lookup(receiverId) ?? tokens.Token(primary);
        if (token is null) return null;
        tokens.Alias(host, token);
        tokens.Alias(receiverId, token);
        return token;
    }

    private static void WritePlaybackDiagnostics(Utf8JsonWriter writer, PlaybackDiagnostics diagnostics)
    {
        var warnings = (diagnostics.WarningHistory ?? diagnostics.Warnings ?? Array.Empty<EngineNotice>())
            .TakeLast(32).ToArray();
        var negotiated = (diagnostics.Negotiated ?? Array.Empty<JsonElement>()).ToArray();
        var peers = (diagnostics.PeerInfo ?? Array.Empty<JsonElement>()).TakeLast(16).ToArray();
        var clock = diagnostics.ClockStatus is { ValueKind: JsonValueKind.Object } status ? status : (JsonElement?)null;

        var tokens = new IdentityTokens();
        foreach (var warning in warnings) tokens.Token(warning.Host);
        if (diagnostics.LastFault is { } fault) tokens.Token(fault.Host);
        foreach (var item in negotiated)
            LinkIdentity(tokens, item.ValueKind == JsonValueKind.Object ? StringProperty(item, "host") : null,
                item.ValueKind == JsonValueKind.Object ? StringProperty(item, "receiver_id") : null);
        foreach (var peer in peers)
            tokens.Token(peer.ValueKind == JsonValueKind.Object ? StringProperty(peer, "host") : null);
        if (clock is { } clockStatus && clockStatus.TryGetProperty("members", out var members) && members.ValueKind == JsonValueKind.Array)
        {
            foreach (var member in members.EnumerateArray())
            {
                if (member.ValueKind != JsonValueKind.Object) continue;
                var host = StringProperty(member, "host");
                var local = StringProperty(member, "local_address");
                var primary = string.IsNullOrWhiteSpace(host) ? local : host;
                var token = tokens.Lookup(primary) ?? tokens.Token(primary);
                if (token is null) continue;
                tokens.Alias(host, token);
                tokens.Alias(local, token);
            }
        }

        writer.WriteStartObject();
        // Project typed measurements only. InputFormat is arbitrary engine text.
        if (diagnostics.StreamRate is int streamRate) writer.WriteNumber("stream_rate", streamRate);
        if (diagnostics.Capture is { } capture)
        {
            writer.WritePropertyName("capture");
            JsonSerializer.Serialize(writer, new
            {
                capture.InputRate, capture.CaptureToSendP95, capture.MaxQueueAge, capture.Underruns,
                capture.PaddedFrames, capture.FullyPaddedPackets, capture.DroppedFrames,
                capture.PlaybackDroppedFrames, capture.OutsidePlaybackDroppedFrames,
                capture.OverflowEvents, capture.Discontinuities, capture.DiscontinuitiesIgnored,
                capture.ScheduledSilenceFrames, capture.Slips, capture.SlipInterval, capture.Rebinds,
                capture.SilentProbes, capture.RebindStorms, Resampled = !capture.BitExact
            }, MeasurementOptions);
        }
        if (diagnostics.Transport is { } transport)
        {
            writer.WritePropertyName("transport");
            JsonSerializer.Serialize(writer, new
            {
                transport.SenderLateRecoveries, transport.TimelineGapFilled, transport.TimelineReanchored,
                transport.TimelineReanchorShiftUs, transport.MaxSendLatenessUs, transport.SkippedPackets
            }, MeasurementOptions);
        }
        writer.WritePropertyName("last_fault");
        if (diagnostics.LastFault is { } lastFault) WriteNotice(writer, lastFault, tokens);
        else writer.WriteNullValue();

        writer.WriteStartArray("warnings");
        foreach (var warning in warnings) WriteNotice(writer, warning, tokens);
        writer.WriteEndArray();

        writer.WriteStartArray("negotiated");
        foreach (var item in negotiated) WriteNegotiated(writer, item, tokens);
        writer.WriteEndArray();

        writer.WritePropertyName("clock_status");
        if (clock is { } clockValue) WriteClockStatus(writer, clockValue, tokens);
        else writer.WriteNullValue();

        writer.WriteStartArray("peer_info");
        foreach (var peer in peers) WritePeerInfo(writer, peer, tokens);
        writer.WriteEndArray();
        writer.WriteEndObject();
    }

    private static void WriteNotice(Utf8JsonWriter writer, EngineNotice notice, IdentityTokens tokens)
    {
        writer.WriteStartObject();
        if (notice.ReceivedAt is { } receivedAt) writer.WriteString("received_at", receivedAt);
        if (notice.LateMs is double late && double.IsFinite(late)) writer.WriteNumber("late_ms", late);
        if (notice.ShiftMs is double shift && double.IsFinite(shift)) writer.WriteNumber("shift_ms", shift);
        WriteSafeString(writer, "code", notice.Code, tokens);
        WriteSafeString(writer, "channel", notice.Channel, tokens);
        WriteNullableBool(writer, "retryable", notice.Retryable);
        WriteSafeString(writer, "reason", notice.Reason, tokens);
        WriteNullableBool(writer, "recovered", notice.Recovered);
        if (notice.StatusFlags is { } flags) writer.WriteNumber("status_flags", flags); else writer.WriteNull("status_flags");
        WriteSafeString(writer, "status_flags_state", notice.StatusFlagsState, tokens);
        WriteSafeString(writer, "outcome", notice.Outcome, tokens);
        if (notice.Round is { } round) writer.WriteNumber("round", round); else writer.WriteNull("round");
        WriteNullableBool(writer, "automatic_recovery_allowed", notice.AutomaticRecoveryAllowed);
        WriteSafeString(writer, "fault_code", notice.FaultCode, tokens);
        WriteSafeString(writer, "probe_error", notice.ProbeError, tokens);
        if (notice.ElapsedMs is { } elapsed) writer.WriteNumber("elapsed_ms", elapsed); else writer.WriteNull("elapsed_ms");
        if (notice.Receivers is { } receivers) writer.WriteNumber("receivers", receivers); else writer.WriteNull("receivers");
        if (notice.Probes is { } probes)
        {
            writer.WriteStartArray("probes");
            foreach (var probe in probes) writer.WriteStringValue(SanitizeMessage(probe, tokens));
            writer.WriteEndArray();
        }
        else writer.WriteNull("probes");
        WriteSafeString(writer, "verdict", notice.Verdict, tokens);
        WriteSafeString(writer, "gateway", notice.Gateway, tokens);
        WriteNullableBool(writer, "gateway_probed", notice.GatewayProbed);
        if (notice.AllFailedForMs is { } failedFor) writer.WriteNumber("all_failed_for_ms", failedFor); else writer.WriteNull("all_failed_for_ms");
        if (notice.Signals is { } signals)
        {
            writer.WriteStartArray("signals");
            foreach (var signal in signals) writer.WriteStringValue(SanitizeMessage(signal, tokens));
            writer.WriteEndArray();
        }
        else writer.WriteNull("signals");
        if (notice.ProcessExitCode is { } exit) writer.WriteNumber("process_exit_code", exit); else writer.WriteNull("process_exit_code");
        WriteNullableString(writer, "member", tokens.Lookup(notice.Host));
        WriteSafeString(writer, "message", notice.Message, tokens);
        writer.WriteEndObject();
    }

    private static void WriteNegotiated(Utf8JsonWriter writer, JsonElement item, IdentityTokens tokens)
    {
        var has = item.ValueKind == JsonValueKind.Object;
        var host = has ? StringProperty(item, "host") : null;
        var receiver = has ? StringProperty(item, "receiver_id") : null;
        writer.WriteStartObject();
        WriteNullableString(writer, "member", tokens.Lookup(host) ?? tokens.Lookup(receiver));
        WriteSafeString(writer, "codec", has ? StringProperty(item, "codec") : null, tokens);
        WriteSafeString(writer, "transport", has ? StringProperty(item, "transport") : null, tokens);
        WriteSafeString(writer, "timing", has ? StringProperty(item, "timing") : null, tokens);
        WriteSafeString(writer, "clock_role", has ? StringProperty(item, "clock_role") : null, tokens);
        WriteSafeString(writer, "channel", has ? StringProperty(item, "channel") : null, tokens);
        WriteNullableScalar(writer, "sync_offset_ms", has ? NumberProperty(item, "sync_offset_ms") : null);
        WriteSafeString(writer, "qualification", has ? StringProperty(item, "qualification") : null, tokens);
        WriteNullableScalar(writer, "sample_rate", has ? NumberProperty(item, "sample_rate") : null);
        WriteNullableScalar(writer, "requested_latency_ms", has ? NumberProperty(item, "requested_latency_ms") : null);
        WriteNullableScalar(writer, "effective_latency_ms", has ? NumberProperty(item, "effective_latency_ms") : null);
        WriteNullableScalar(writer, "force_latency", has ? BoolProperty(item, "force_latency") : null);
        WriteNullableScalar(writer, "receiver_latency_min_ms", has ? NumberProperty(item, "receiver_latency_min_ms") : null);
        WriteNullableScalar(writer, "receiver_latency_min_samples", has ? NumberProperty(item, "receiver_latency_min_samples") : null);
        writer.WriteEndObject();
    }

    private static void WriteClockStatus(Utf8JsonWriter writer, JsonElement status, IdentityTokens tokens)
    {
        writer.WriteStartObject();
        WriteSafeString(writer, "phase", StringProperty(status, "phase"), tokens);
        WriteNullableScalar(writer, "event_port", NumberProperty(status, "event_port"));
        WriteNullableScalar(writer, "general_port", NumberProperty(status, "general_port"));
        writer.WritePropertyName("mmcss");
        if (status.TryGetProperty("mmcss", out var mmcss) && mmcss.ValueKind == JsonValueKind.Array
            && mmcss.EnumerateArray().All(entry => entry.ValueKind is JsonValueKind.True or JsonValueKind.False))
        {
            writer.WriteStartArray();
            foreach (var entry in mmcss.EnumerateArray()) writer.WriteBooleanValue(entry.GetBoolean());
            writer.WriteEndArray();
        }
        else writer.WriteNullValue();
        writer.WritePropertyName("network");
        if (status.TryGetProperty("network", out var network) && network.ValueKind == JsonValueKind.Object)
        {
            writer.WriteStartObject();
            WriteNullableScalar(writer, "event_received", NumberProperty(network, "event_received"));
            WriteNullableScalar(writer, "general_received", NumberProperty(network, "general_received"));
            WriteNullableScalar(writer, "unknown_peer", NumberProperty(network, "unknown_peer"));
            WriteNullableScalar(writer, "receive_errors", NumberProperty(network, "receive_errors"));
            WriteSocketFailure(writer, "last_receive_error", network, tokens);
            writer.WriteEndObject();
        }
        else writer.WriteNullValue();
        writer.WriteStartArray("members");
        if (status.TryGetProperty("members", out var members) && members.ValueKind == JsonValueKind.Array)
            foreach (var member in members.EnumerateArray()) WriteClockMember(writer, member, tokens);
        writer.WriteEndArray();
        writer.WriteEndObject();
    }

    private static void WriteClockMember(Utf8JsonWriter writer, JsonElement member, IdentityTokens tokens)
    {
        if (member.ValueKind != JsonValueKind.Object) { writer.WriteNullValue(); return; }
        var host = StringProperty(member, "host");
        var local = StringProperty(member, "local_address");
        writer.WriteStartObject();
        WriteNullableString(writer, "member", tokens.Lookup(host) ?? tokens.Lookup(local));
        WriteSafeString(writer, "mode", StringProperty(member, "mode"), tokens);
        WriteNullableScalar(writer, "exchanges", NumberProperty(member, "exchanges"));
        WriteNullableScalar(writer, "ready", BoolProperty(member, "ready"));
        WriteNullableScalar(writer, "last_exchange_age_ms", NumberProperty(member, "last_exchange_age_ms"));
        WriteNullableScalar(writer, "offset_ns", NumberProperty(member, "offset_ns"));
        WriteSafeString(writer, "offset_source", StringProperty(member, "offset_source"), tokens);
        WriteNullableScalar(writer, "grants", NumberProperty(member, "grants"));
        WriteNullableScalar(writer, "received_grants", NumberProperty(member, "received_grants"));
        WriteNullableScalar(writer, "active_subscriptions", NumberProperty(member, "active_subscriptions"));
        WriteNullableScalar(writer, "round_trip_ns", NumberProperty(member, "round_trip_ns"));
        WriteNullableScalar(writer, "jitter_ns", NumberProperty(member, "jitter_ns"));
        WriteSafeString(writer, "phase", StringProperty(member, "phase"), tokens);
        WriteNullableScalar(writer, "exchange_timeout_ms", NumberProperty(member, "exchange_timeout_ms"));
        WriteNullableScalar(writer, "bmca_priority1", NumberProperty(member, "bmca_priority1"));
        WriteNullableScalar(writer, "bmca_clock_class", NumberProperty(member, "bmca_clock_class"));
        WriteNullableScalar(writer, "bmca_priority2", NumberProperty(member, "bmca_priority2"));
        WriteNullableScalar(writer, "bmca_steps_removed", NumberProperty(member, "bmca_steps_removed"));
        WriteNullableScalar(writer, "better_master", BoolProperty(member, "better_master"));
        writer.WritePropertyName("packets");
        if (member.TryGetProperty("packets", out var packets) && packets.ValueKind == JsonValueKind.Object)
            WriteClockPackets(writer, packets, tokens);
        else writer.WriteNullValue();
        writer.WriteEndObject();
    }

    private static void WriteClockPackets(Utf8JsonWriter writer, JsonElement packets, IdentityTokens tokens)
    {
        writer.WriteStartObject();
        WriteNullableScalar(writer, "raw_received", NumberProperty(packets, "raw_received"));
        writer.WritePropertyName("received_by_type");
        if (packets.TryGetProperty("received_by_type", out var types) && types.ValueKind == JsonValueKind.Array
            && types.EnumerateArray().All(entry => entry.ValueKind == JsonValueKind.Number))
        {
            writer.WriteStartArray();
            foreach (var entry in types.EnumerateArray()) entry.WriteTo(writer);
            writer.WriteEndArray();
        }
        else writer.WriteNullValue();
        WriteNullableScalar(writer, "rejected", NumberProperty(packets, "rejected"));
        WriteSafeString(writer, "last_rejection", StringProperty(packets, "last_rejection"), tokens);
        // This nested field retains the last out-of-range sample, even when the
        // latest rejection was unrelated. The current RTT lives on the member.
        var rejectedRtt = NumberProperty(packets, "last_round_trip_ns");
        WriteNullableScalar(writer, "last_round_trip_ns", rejectedRtt);
        WriteNullableScalar(writer, "last_rejected_round_trip_ns", rejectedRtt);
        WriteNullableScalar(writer, "send_errors", NumberProperty(packets, "send_errors"));
        WriteSocketFailure(writer, "last_send_error", packets, tokens);
        WriteNullableScalar(writer, "pdelay_responses", NumberProperty(packets, "pdelay_responses"));
        WriteNullableScalar(writer, "subscription_requests_sent", NumberProperty(packets, "subscription_requests_sent"));
        WriteNullableScalar(writer, "subscription_send_errors", NumberProperty(packets, "subscription_send_errors"));
        WriteNullableScalar(writer, "grant_tlv_checked", NumberProperty(packets, "grant_tlv_checked"));
        WriteNullableScalar(writer, "grant_accepted", NumberProperty(packets, "grant_accepted"));
        WriteNullableScalar(writer, "grant_rejected_replay", NumberProperty(packets, "grant_rejected_replay"));
        WriteNullableScalar(writer, "grant_rejected_fields", NumberProperty(packets, "grant_rejected_fields"));
        WriteNullableScalar(writer, "grant_rejected_no_pending_or_stale", NumberProperty(packets, "grant_rejected_no_pending_or_stale"));
        writer.WriteEndObject();
    }

    private static void WriteSocketFailure(Utf8JsonWriter writer, string name, JsonElement owner, IdentityTokens tokens)
    {
        writer.WritePropertyName(name);
        if (owner.TryGetProperty(name, out var error) && error.ValueKind == JsonValueKind.Object)
        {
            writer.WriteStartObject();
            WriteSafeString(writer, "kind", StringProperty(error, "kind"), tokens);
            WriteNullableScalar(writer, "os_code", NumberProperty(error, "os_code"));
            writer.WriteEndObject();
        }
        else writer.WriteNullValue();
    }

    private static void WritePeerInfo(Utf8JsonWriter writer, JsonElement peer, IdentityTokens tokens)
    {
        var has = peer.ValueKind == JsonValueKind.Object;
        writer.WriteStartObject();
        WriteNullableString(writer, "member", has ? tokens.Lookup(StringProperty(peer, "host")) : null);
        WriteSafeString(writer, "model", has ? StringProperty(peer, "model") : null, tokens);
        WriteSafeString(writer, "source_version", has ? StringProperty(peer, "source_version") : null, tokens);
        writer.WriteEndObject();
    }

    private static string? StringProperty(JsonElement owner, string name)
        => Scalar(owner, name, value => value.ValueKind == JsonValueKind.String) is { } value ? value.GetString() : null;

    private static JsonElement? NumberProperty(JsonElement owner, string name)
        => Scalar(owner, name, value => value.ValueKind == JsonValueKind.Number);

    private static JsonElement? BoolProperty(JsonElement owner, string name)
        => Scalar(owner, name, value => value.ValueKind is JsonValueKind.True or JsonValueKind.False);

    private static JsonElement? Scalar(JsonElement owner, string name, Func<JsonElement, bool> allowed)
        => owner.ValueKind == JsonValueKind.Object && owner.TryGetProperty(name, out var value) && allowed(value) ? value.Clone() : null;

    private static void WriteNullableString(Utf8JsonWriter writer, string name, string? value)
    {
        if (value is null) writer.WriteNull(name); else writer.WriteString(name, value);
    }

    private static void WriteSafeString(Utf8JsonWriter writer, string name, string? value, IdentityTokens tokens)
        => WriteNullableString(writer, name, SanitizeMessage(value, tokens));

    private static void WriteNullableBool(Utf8JsonWriter writer, string name, bool? value)
    {
        if (value is null) writer.WriteNull(name); else writer.WriteBoolean(name, value.Value);
    }

    private static void WriteNullableScalar(Utf8JsonWriter writer, string name, JsonElement? value)
    {
        writer.WritePropertyName(name);
        if (value is { } scalar) scalar.WriteTo(writer); else writer.WriteNullValue();
    }

    private static string? SanitizeMessage(string? message, IdentityTokens tokens)
    {
        if (message is null) return null;
        message = DiagnosticText.Protect(message);
        foreach (var (raw, token) in tokens.Ordered)
            message = message.Replace(raw, token, StringComparison.OrdinalIgnoreCase);
        message = MacPair.Replace(message, "[redacted]");
        message = MacBare.Replace(message, "[redacted]");
        message = Ipv4Mapped.Replace(message, "[redacted]");
        message = Ipv4.Replace(message, "[redacted]");
        message = Ipv6Compressed.Replace(message, "[redacted]");
        message = Ipv6Expanded.Replace(message, "[redacted]");
        return message;
    }

    private static IReadOnlyDictionary<string, ulong> SelectCounters(IReadOnlyDictionary<string, ulong>? counters, string[] names)
    {
        var selected = new Dictionary<string, ulong>();
        foreach (var name in names)
            if (counters?.TryGetValue(name, out var value) == true && value > 0) selected.Add(name, value);
        return selected;
    }

    public static string Write(string directory, string content)
    {
        Directory.CreateDirectory(directory);
        var path = Path.Combine(directory, $"AirFlash-diagnostics-{DateTime.Now:yyyyMMdd-HHmmss}.json");
        File.WriteAllText(path, content);
        return path;
    }
}
