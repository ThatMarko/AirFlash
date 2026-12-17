using System.Text.Json;
using AirFlash.Core;
using Xunit;
namespace AirFlash.Tests;

public sealed class DiagnosticExportTests
{
    [Fact]
    public void The_bundle_carries_versions_os_and_the_session()
    {
        using var document = JsonDocument.Parse("""{"packets":7}""");
        var text = DiagnosticExport.Compose("0.5.4", "0.1.0", document.RootElement);
        using var bundle = JsonDocument.Parse(text);
        Assert.Equal("0.5.4", bundle.RootElement.Text("app_version"));
        Assert.Equal("0.1.0", bundle.RootElement.Text("engine_version"));
        Assert.False(string.IsNullOrWhiteSpace(bundle.RootElement.Text("os")));
        Assert.Equal(7, bundle.RootElement.GetProperty("session").Integer("packets"));
        Assert.False(bundle.RootElement.TryGetProperty("log_tail", out _));
        Assert.False(string.IsNullOrWhiteSpace(bundle.RootElement.Text("generated_at")));
        Assert.False(bundle.RootElement.TryGetProperty("counter_delta_history", out _));
        Assert.False(bundle.RootElement.TryGetProperty("discovery", out _));
    }

    [Fact]
    public void A_bundle_without_a_session_still_parses()
    {
        var text = DiagnosticExport.Compose("0.5.4", "0.1.0", null);
        using var bundle = JsonDocument.Parse(text);
        Assert.False(bundle.RootElement.TryGetProperty("session", out _));
        Assert.False(bundle.RootElement.TryGetProperty("log_tail", out _));
    }

    [Fact]
    public void Saved_counter_history_preserves_values_and_omits_private_or_unknown_fields()
    {
        var receipt = DateTimeOffset.Parse("2026-01-01T00:00:00Z");
        const string privateText = "synthetic-secret@192.0.2.45-C:/Synthetic/Private";
        var history = new PlaybackCounterDelta[]
        {
            new(receipt, 1, null, "capture_metrics", new Dictionary<string, ulong>
            {
                ["padded_frames"] = ulong.MaxValue,
                ["underrun_packets"] = 0,
                [privateText] = 12,
                ["sender_late_recoveries"] = 3
            }),
            new(receipt.AddSeconds(1), 2, 7, "transport_metrics", new Dictionary<string, ulong>
            {
                ["sender_late_recoveries"] = 2, [privateText] = 99
            }, [new(1, new Dictionary<string, ulong>
            {
                ["retransmit_requests"] = 4, ["retransmits_sent"] = 3,
                ["padded_frames"] = 999, [privateText] = 45
            }) { ObservedHost = privateText }]),
            new(receipt, 3, 8, privateText, new Dictionary<string, ulong> { ["padded_frames"] = 1 })
        };

        var text = DiagnosticExport.Compose("0.3.2-rc.1", "0.1.0", null, history);
        using var bundle = JsonDocument.Parse(text);
        var saved = bundle.RootElement.GetProperty("counter_delta_history");
        Assert.Equal(2, saved.GetArrayLength());
        Assert.Equal(receipt, saved[0].GetProperty("received_at").GetDateTimeOffset());
        Assert.Equal(1, saved[0].Integer("attempt"));
        Assert.Equal(JsonValueKind.Null, saved[0].GetProperty("session_epoch").ValueKind);
        Assert.Equal(ulong.MaxValue, saved[0].GetProperty("counters").GetProperty("padded_frames").GetUInt64());
        Assert.Single(saved[0].GetProperty("counters").EnumerateObject());
        Assert.Equal(7, saved[1].Integer("session_epoch"));
        Assert.Equal(2UL, saved[1].GetProperty("counters").GetProperty("sender_late_recoveries").GetUInt64());
        var member = Assert.Single(saved[1].GetProperty("members").EnumerateArray());
        Assert.Equal(1, member.Integer("member"));
        Assert.Equal(2, member.GetProperty("counters").EnumerateObject().Count());
        Assert.DoesNotContain(privateText, text);
        Assert.DoesNotContain("host", text, StringComparison.OrdinalIgnoreCase);
    }

    [Fact]
    public void Saved_history_keeps_only_the_latest_capacity_reports_and_supported_members()
    {
        var receipt = DateTimeOffset.Parse("2026-01-01T00:00:00Z");
        var history = Enumerable.Range(0, PlaybackCounterHistory.Capacity + 4).Select(index =>
            new PlaybackCounterDelta(receipt.AddSeconds(index), 1, 1, "transport_metrics", null,
                Enumerable.Range(256, PlaybackCounterHistory.MemberCapacity + 2).Select(member => new MemberCounterDelta(member,
                    new Dictionary<string, ulong> { ["media_send_errors"] = 1 })).ToArray())).ToArray();

        using var bundle = JsonDocument.Parse(DiagnosticExport.Compose("test", "test", null, history));
        var saved = bundle.RootElement.GetProperty("counter_delta_history");
        Assert.Equal(PlaybackCounterHistory.Capacity, saved.GetArrayLength());
        Assert.Equal(receipt.AddSeconds(4), saved[0].GetProperty("received_at").GetDateTimeOffset());
        Assert.All(saved.EnumerateArray(), report =>
            Assert.Equal(Enumerable.Range(256, PlaybackCounterHistory.MemberCapacity).Select(id => (long)id),
                report.GetProperty("members").EnumerateArray().Select(member => member.Integer("member")!.Value)));
    }

    [Fact]
    public void Compose_sanitizes_scoped_and_ipv4_mapped_ipv6_in_diagnostics_fields()
    {
        var diagnostics = new PlaybackDiagnostics
        {
            LastFault = new EngineNotice("host_error", "192.0.2.10", "desktop",
                "peer fe80::1234%12 failed at ::ffff:192.0.2.1 secret")
        };
        var text = DiagnosticExport.Compose("test", "test", null, null, null, diagnostics);
        using var bundle = JsonDocument.Parse(text);
        var message = bundle.RootElement.GetProperty("playback_diagnostics")
            .GetProperty("last_fault").Text("message");
        Assert.DoesNotContain("fe80::1234", message);
        Assert.DoesNotContain("%12", message);
        Assert.DoesNotContain("192.0.2.1", message);
        Assert.DoesNotContain(".0.2.1", message);
        Assert.DoesNotContain("192.0.2.10", message);
    }

    [Fact]
    public void Compose_exports_preemption_local_network_evidence()
    {
        var diagnostics = new PlaybackDiagnostics
        {
            WarningHistory =
            [
                new EngineNotice("preemption_local_network", "", "preemption", "all failed")
                {
                    Receivers = 2, Probes = ["dead", "dead"], Verdict = "local_network",
                    Gateway = "unreachable", GatewayProbed = true, AllFailedForMs = 42
                }
            ]
        };
        var text = DiagnosticExport.Compose("test", "test", null, null, null, diagnostics);
        using var bundle = JsonDocument.Parse(text);
        var warning = Assert.Single(bundle.RootElement.GetProperty("playback_diagnostics")
            .GetProperty("warnings").EnumerateArray());
        Assert.Equal(2, warning.Integer("receivers"));
        Assert.Equal("dead", warning.GetProperty("probes")[0].GetString());
        Assert.Equal("local_network", warning.Text("verdict"));
        Assert.Equal("unreachable", warning.Text("gateway"));
        Assert.True(warning.GetProperty("gateway_probed").GetBoolean());
        Assert.Equal(42, warning.Integer("all_failed_for_ms"));
    }

    [Theory]
    [InlineData(-1L, null)]
    [InlineData(2147483648L, null)]
    [InlineData(long.MaxValue, null)]
    [InlineData(0L, 0)]
    [InlineData(2L, 2)]
    public void An_optional_receiver_count_cannot_invalidate_the_warning(long receivers, int? expected)
    {
        var warning = EngineNotice.Parse(JsonSerializer.SerializeToElement(new
        {
            code = "probe_result", channel = "preemption", message = "probe finished", receivers
        }));
        Assert.Equal(expected, warning.Receivers);
        Assert.Equal("probe_result", warning.Code);
        Assert.Equal("probe finished", warning.Message);
    }

    [Fact]
    public void Compose_with_diagnostics_adds_redacted_playback_diagnostics()
    {
        var userPath = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), "SyntheticPrivate", "config.json");
        var diagnostics = new PlaybackDiagnostics
        {
            LastFault = new EngineNotice("host_error", "192.0.2.10", "desktop",
                $"engine exited at 192.0.2.10; raw 203.0.113.77; mac AA:BB:CC:DD:EE:99; path {userPath}")
            { Retryable = null, ProcessExitCode = unchecked((int)0xC0000374) },
            WarningHistory = new[]
            {
                new EngineNotice("automatic_start_probe", "192.0.2.10", "preemption", "probe for 192.0.2.10")
                { Recovered = false, StatusFlags = 0, Round = 1, AutomaticRecoveryAllowed = false, Signals = ["FeedbackLost"] },
                new EngineNotice("preemption_probe", "192.0.2.10", "preemption", "outcome BusyElsewhere")
                { Recovered = true, StatusFlags = null, Outcome = "BusyElsewhere", Round = 2 }
            },
            Negotiated = new[]
            {
                Json("""{"receiver_id":"AA:BB:CC:DD:EE:01","host":"192.0.2.10","port":7000,"data_port":7001,"control_port":7002,"clock_role":"sender","codec":"alac","transport":"realtime","timing":"ptp","channel":"stereo","sync_offset_ms":-12,"qualification":"experimental","sample_rate":48000,"requested_latency_ms":50,"effective_latency_ms":55.5,"force_latency":false,"receiver_latency_min_ms":40.0,"receiver_latency_min_samples":1920,"measured_latency_ms":null,"unknown_key":"secret-unknown"}""")
            },
            ClockStatus = Json("""{"event":"clock_status","phase":"ready","event_port":319,"general_port":320,"mmcss":[true,false],"engine_path":"C:/Synthetic/engine/airflash-engine.exe","network":{"event_received":12,"general_received":3,"unknown_peer":1,"receive_errors":2,"last_receive_error":{"operation":"recv","kind":"WouldBlock","os_code":10035},"unknown_network":"drop"},"members":[{"host":"192.0.2.10","local_address":"192.0.2.50","clock_id":123456789,"mode":"receiver","exchanges":8,"ready":true,"last_exchange_age_ms":120,"offset_ns":-1500.5,"offset_source":"delay","grants":4,"received_grants":5,"active_subscriptions":2,"round_trip_ns":250000.0,"jitter_ns":500.0,"phase":"locked","exchange_timeout_ms":3000,"bmca_priority1":128,"bmca_clock_class":6,"bmca_priority2":128,"bmca_grandmaster":999999,"bmca_steps_removed":2,"better_master":false,"packets":{"raw_received":100,"received_by_type":[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16],"rejected":2,"last_rejection":"offset_jump","last_round_trip_ns":222.0,"send_errors":1,"last_send_error":{"operation":"send","kind":"TimedOut","os_code":10060},"pdelay_responses":3,"subscription_requests_sent":4,"subscription_send_errors":0,"grant_tlv_checked":5,"grant_accepted":2,"grant_rejected_replay":1,"grant_rejected_fields":0,"grant_rejected_no_pending_or_stale":1,"unknown_packet_field":"drop"}}]}"""),
            PeerInfo = new[]
            {
                Json("""{"host":"192.0.2.10","model":"AudioAccessory5,1","source_version":"870.14.1","device_id":"AA:BB:CC:DD:EE:01","extra":"drop-me"}""")
            }
        };

        var text = DiagnosticExport.Compose("test", "test", null, null, null, diagnostics);
        using var bundle = JsonDocument.Parse(text);
        var root = bundle.RootElement;
        Assert.Equal("test", root.Text("app_version"));
        Assert.Equal("test", root.Text("engine_version"));
        Assert.False(root.TryGetProperty("session", out _));
        Assert.False(root.TryGetProperty("counter_delta_history", out _));
        Assert.False(root.TryGetProperty("discovery", out _));
        var playback = root.GetProperty("playback_diagnostics");

        var fault = playback.GetProperty("last_fault");
        Assert.Equal("host_error", fault.Text("code"));
        Assert.Equal("desktop", fault.Text("channel"));
        Assert.Equal(unchecked((int)0xC0000374), fault.Integer("process_exit_code"));
        Assert.Equal("receiver-1", fault.Text("member"));
        Assert.Contains("receiver-1", fault.Text("message"));
        Assert.Contains("[user-path]", fault.Text("message"));
        Assert.Contains("[redacted]", fault.Text("message"));
        Assert.Equal(JsonValueKind.Null, fault.GetProperty("retryable").ValueKind);
        Assert.Equal(JsonValueKind.Null, fault.GetProperty("status_flags").ValueKind);

        var warnings = playback.GetProperty("warnings");
        Assert.Equal(2, warnings.GetArrayLength());
        Assert.Equal("automatic_start_probe", warnings[0].Text("code"));
        Assert.Equal(0UL, warnings[0].GetProperty("status_flags").GetUInt64());
        Assert.Equal("receiver-1", warnings[0].Text("member"));
        Assert.Equal("FeedbackLost", warnings[0].GetProperty("signals")[0].GetString());
        Assert.False(warnings[0].GetProperty("automatic_recovery_allowed").GetBoolean());
        Assert.Equal("preemption_probe", warnings[1].Text("code"));
        Assert.Equal(JsonValueKind.Null, warnings[1].GetProperty("status_flags").ValueKind);
        Assert.Equal("BusyElsewhere", warnings[1].Text("outcome"));
        Assert.Equal(2, warnings[1].Integer("round"));
        Assert.True(warnings[1].GetProperty("recovered").GetBoolean());

        var negotiated = Assert.Single(playback.GetProperty("negotiated").EnumerateArray());
        Assert.Equal("receiver-1", negotiated.Text("member"));
        Assert.Equal("alac", negotiated.Text("codec"));
        Assert.Equal("realtime", negotiated.Text("transport"));
        Assert.Equal("ptp", negotiated.Text("timing"));
        Assert.Equal("sender", negotiated.Text("clock_role"));
        Assert.Equal("stereo", negotiated.Text("channel"));
        Assert.Equal(-12, negotiated.Integer("sync_offset_ms"));
        Assert.Equal("experimental", negotiated.Text("qualification"));
        Assert.Equal(48000, negotiated.Integer("sample_rate"));
        Assert.Equal(50, negotiated.Integer("requested_latency_ms"));
        Assert.Equal(55.5, negotiated.Number("effective_latency_ms"));
        Assert.False(negotiated.GetProperty("force_latency").GetBoolean());
        Assert.Equal(40.0, negotiated.Number("receiver_latency_min_ms"));
        Assert.Equal(1920, negotiated.Integer("receiver_latency_min_samples"));
        Assert.False(negotiated.TryGetProperty("host", out _));
        Assert.False(negotiated.TryGetProperty("receiver_id", out _));
        Assert.False(negotiated.TryGetProperty("port", out _));
        Assert.False(negotiated.TryGetProperty("data_port", out _));
        Assert.False(negotiated.TryGetProperty("control_port", out _));
        Assert.False(negotiated.TryGetProperty("measured_latency_ms", out _));
        Assert.False(negotiated.TryGetProperty("unknown_key", out _));

        var clock = playback.GetProperty("clock_status");
        Assert.Equal("ready", clock.Text("phase"));
        Assert.Equal(319, clock.Integer("event_port"));
        Assert.Equal(320, clock.Integer("general_port"));
        Assert.Equal(2, clock.GetProperty("mmcss").GetArrayLength());
        Assert.True(clock.GetProperty("mmcss")[0].GetBoolean());
        Assert.Equal(12, clock.GetProperty("network").Integer("event_received"));
        Assert.Equal(10035, clock.GetProperty("network").GetProperty("last_receive_error").Integer("os_code"));
        Assert.False(clock.GetProperty("network").TryGetProperty("unknown_network", out _));
        Assert.False(clock.TryGetProperty("engine_path", out _));
        var member = Assert.Single(clock.GetProperty("members").EnumerateArray());
        Assert.Equal("receiver-1", member.Text("member"));
        Assert.Equal("receiver", member.Text("mode"));
        Assert.Equal(8, member.Integer("exchanges"));
        Assert.True(member.GetProperty("ready").GetBoolean());
        Assert.Equal("delay", member.Text("offset_source"));
        Assert.Equal(128, member.Integer("bmca_priority1"));
        Assert.Equal(2, member.Integer("bmca_steps_removed"));
        Assert.False(member.GetProperty("better_master").GetBoolean());
        Assert.False(member.TryGetProperty("host", out _));
        Assert.False(member.TryGetProperty("local_address", out _));
        Assert.False(member.TryGetProperty("clock_id", out _));
        Assert.False(member.TryGetProperty("bmca_grandmaster", out _));
        var packets = member.GetProperty("packets");
        Assert.Equal(100, packets.Integer("raw_received"));
        Assert.Equal(16, packets.GetProperty("received_by_type").GetArrayLength());
        Assert.Equal("offset_jump", packets.Text("last_rejection"));
        Assert.Equal(10060, packets.GetProperty("last_send_error").Integer("os_code"));
        Assert.Equal("TimedOut", packets.GetProperty("last_send_error").Text("kind"));
        Assert.False(packets.TryGetProperty("unknown_packet_field", out _));

        var peer = Assert.Single(playback.GetProperty("peer_info").EnumerateArray());
        Assert.Equal("receiver-1", peer.Text("member"));
        Assert.Equal("AudioAccessory5,1", peer.Text("model"));
        Assert.Equal("870.14.1", peer.Text("source_version"));
        Assert.False(peer.TryGetProperty("host", out _));
        Assert.False(peer.TryGetProperty("device_id", out _));

        foreach (var forbidden in new[]
        {
            "192.0.2.10", "192.0.2.50", "203.0.113.77", "AA:BB:CC:DD:EE:01", "AA:BB:CC:DD:EE:99",
            userPath, "C:/Synthetic/engine", "secret-unknown", "drop-me", "action_hint", "\"host\""
        })
            Assert.DoesNotContain(forbidden, text, StringComparison.OrdinalIgnoreCase);
    }

    [Fact]
    public void Pre_identity_hostname_failure_exports_tokenized_member_and_message()
    {
        const string host = "synthetic-private-nas.local";
        var diagnostics = new PlaybackDiagnostics
        {
            LastFault = new EngineNotice("network_error", host, "desktop", $"Cannot resolve IPv4 address: {host}", true)
        };
        var text = DiagnosticExport.Compose("test", "test", null, null, null, diagnostics);
        using var bundle = JsonDocument.Parse(text);
        var fault = bundle.RootElement.GetProperty("playback_diagnostics").GetProperty("last_fault");
        Assert.Equal("network_error", fault.Text("code"));
        Assert.Equal("receiver-1", fault.Text("member"));
        Assert.Equal("Cannot resolve IPv4 address: receiver-1", fault.Text("message"));
        Assert.Equal(JsonValueKind.Null, fault.GetProperty("status_flags_state").ValueKind);
        Assert.Equal(JsonValueKind.Null, fault.GetProperty("probe_error").ValueKind);
        Assert.DoesNotContain(host, text, StringComparison.OrdinalIgnoreCase);
    }

    [Theory]
    [InlineData("""{"event":"warning","host":"192.0.2.10","message":"x"}""", null, null)]
    [InlineData("""{"event":"warning","host":"192.0.2.10","status_flags_state":5,"probe_error":true,"message":"x"}""", null, null)]
    [InlineData("""{"event":"warning","host":"192.0.2.10","status_flags_state":"missing","message":"x"}""", "missing", null)]
    [InlineData("""{"event":"warning","host":"192.0.2.10","status_flags_state":"invalid","probe_error":"probe failed","message":"x"}""", "invalid", "probe failed")]
    [InlineData("""{"event":"warning","host":"192.0.2.10","status_flags_state":"not_read","probe_error":"probe timeout","message":"x"}""", "not_read", "probe timeout")]
    public void Engine_notice_parses_status_flags_state_and_probe_error(string json, string? state, string? error)
    {
        var notice = EngineNotice.Parse(Json(json));
        Assert.Equal(state, notice.StatusFlagsState);
        Assert.Equal(error, notice.ProbeError);
    }

    [Fact]
    public void Playback_diagnostics_export_status_flags_state_and_sanitized_probe_error()
    {
        var userPath = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), "AirFlashSynthetic", "probe.json");
        const string host = "synthetic-probe-host.local";
        var diagnostics = new PlaybackDiagnostics
        {
            WarningHistory = new[]
            {
                new EngineNotice("automatic_start_probe", host, "preemption", "probe") { StatusFlagsState = "not_read", ProbeError = $"probe failed for {host} at 203.0.113.77 path {userPath}" },
                new EngineNotice("ownership_timeout", host, "preemption", "timeout") { StatusFlagsState = "invalid" },
                new EngineNotice("preemption_probe", host, "preemption", "probe")
            }
        };
        var text = DiagnosticExport.Compose("test", "test", null, null, null, diagnostics);
        using var bundle = JsonDocument.Parse(text);
        var warnings = bundle.RootElement.GetProperty("playback_diagnostics").GetProperty("warnings");
        Assert.Equal(3, warnings.GetArrayLength());
        Assert.Equal("not_read", warnings[0].Text("status_flags_state"));
        Assert.Equal("receiver-1", warnings[0].Text("member"));
        Assert.Contains("receiver-1", warnings[0].Text("probe_error"));
        Assert.Contains("[redacted]", warnings[0].Text("probe_error"));
        Assert.Contains("[user-path]", warnings[0].Text("probe_error"));
        Assert.Equal("invalid", warnings[1].Text("status_flags_state"));
        Assert.Equal(JsonValueKind.Null, warnings[1].GetProperty("probe_error").ValueKind);
        Assert.Equal(JsonValueKind.Null, warnings[2].GetProperty("status_flags_state").ValueKind);
        Assert.Equal(JsonValueKind.Null, warnings[2].GetProperty("probe_error").ValueKind);
        Assert.DoesNotContain(host, text, StringComparison.OrdinalIgnoreCase);
        Assert.DoesNotContain("203.0.113.77", text, StringComparison.Ordinal);
        Assert.DoesNotContain(userPath, text, StringComparison.OrdinalIgnoreCase);
    }

    [Fact]
    public void Playback_diagnostics_sanitize_all_free_form_fields()
    {
        const string host = "synthetic-private-host.local";
        const string secret = "synthetic-password-value";
        var userPath = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), "AirFlashSynthetic", "config.json");
        var hostile = $"host {host} ip 203.0.113.77 mac AA:BB:CC:DD:EE:99 path {userPath} password={secret}";
        EngineNotice Notice(string code) => new(code, host, "preemption", hostile)
        {
            Reason = hostile, Outcome = hostile, FaultCode = hostile, StatusFlagsState = hostile,
            ProbeError = hostile, Signals = ["FeedbackLost", hostile]
        };
        var clock = Json(JsonSerializer.Serialize(new
        {
            phase = hostile,
            network = new { last_receive_error = new { kind = hostile, os_code = 10035 } },
            members = new[]
            {
                new
                {
                    host,
                    mode = hostile,
                    offset_source = hostile,
                    phase = hostile,
                    packets = new { last_rejection = hostile, last_send_error = new { kind = hostile, os_code = 10060 } }
                }
            }
        }));
        var negotiated = Json(JsonSerializer.Serialize(new
        {
            host, receiver_id = "synthetic-receiver", codec = hostile, transport = hostile, timing = hostile,
            clock_role = hostile, channel = hostile, qualification = hostile
        }));
        var peer = Json(JsonSerializer.Serialize(new { host, model = hostile, source_version = hostile }));
        var diagnostics = new PlaybackDiagnostics
        {
            LastFault = Notice("host_error"),
            WarningHistory = [Notice("synthetic_warning")],
            Negotiated = [negotiated],
            ClockStatus = clock,
            PeerInfo = [peer]
        };

        var text = DiagnosticExport.Compose("test", "test", null, null, null, diagnostics);
        using var bundle = JsonDocument.Parse(text);
        var playback = bundle.RootElement.GetProperty("playback_diagnostics");
        void Sanitized(string? value, string field)
        {
            Assert.True(!string.IsNullOrEmpty(value), field);
            Assert.True(!value!.Contains(host, StringComparison.OrdinalIgnoreCase), field);
            Assert.DoesNotContain("203.0.113.77", value, StringComparison.Ordinal);
            Assert.DoesNotContain("AA:BB:CC:DD:EE:99", value, StringComparison.OrdinalIgnoreCase);
            Assert.DoesNotContain(userPath, value, StringComparison.OrdinalIgnoreCase);
            Assert.DoesNotContain(secret, value, StringComparison.OrdinalIgnoreCase);
        }
        foreach (var notice in new[] { playback.GetProperty("last_fault"), playback.GetProperty("warnings")[0] })
        {
            foreach (var field in new[] { "code", "channel", "message", "reason", "outcome", "fault_code", "status_flags_state", "probe_error" })
                Sanitized(notice.GetProperty(field).GetString(), field);
            var signals = notice.GetProperty("signals");
            Assert.Equal("FeedbackLost", signals[0].GetString());
            Sanitized(signals[1].GetString(), "signals");
        }
        var negotiatedOut = Assert.Single(playback.GetProperty("negotiated").EnumerateArray());
        Assert.Equal("receiver-1", negotiatedOut.Text("member"));
        foreach (var field in new[] { "codec", "transport", "timing", "clock_role", "channel", "qualification" })
            Sanitized(negotiatedOut.Text(field), field);
        var clockOut = playback.GetProperty("clock_status");
        Sanitized(clockOut.Text("phase"), "phase");
        Sanitized(clockOut.GetProperty("network").GetProperty("last_receive_error").Text("kind"), "kind");
        var member = Assert.Single(clockOut.GetProperty("members").EnumerateArray());
        Assert.Equal("receiver-1", member.Text("member"));
        Sanitized(member.Text("mode"), "mode");
        Sanitized(member.Text("offset_source"), "offset_source");
        Sanitized(member.Text("phase"), "phase");
        var packets = member.GetProperty("packets");
        Sanitized(packets.Text("last_rejection"), "last_rejection");
        Sanitized(packets.GetProperty("last_send_error").Text("kind"), "kind");
        var peerOut = Assert.Single(playback.GetProperty("peer_info").EnumerateArray());
        Assert.Equal("receiver-1", peerOut.Text("member"));
        Sanitized(peerOut.Text("model"), "model");
        Sanitized(peerOut.Text("source_version"), "source_version");

        foreach (var forbidden in new[] { host, "203.0.113.77", "AA:BB:CC:DD:EE:99", userPath, secret })
            Assert.DoesNotContain(forbidden, text, StringComparison.OrdinalIgnoreCase);
    }

    [Fact]
    public void Compose_tolerates_missing_diagnostic_fields()
    {
        using (var emptyBundle = JsonDocument.Parse(DiagnosticExport.Compose("test", "test", null, null, null, new PlaybackDiagnostics())))
        {
            var playback = emptyBundle.RootElement.GetProperty("playback_diagnostics");
            Assert.Equal(JsonValueKind.Null, playback.GetProperty("last_fault").ValueKind);
            Assert.Equal(0, playback.GetProperty("warnings").GetArrayLength());
            Assert.Equal(0, playback.GetProperty("negotiated").GetArrayLength());
            Assert.Equal(JsonValueKind.Null, playback.GetProperty("clock_status").ValueKind);
            Assert.Equal(0, playback.GetProperty("peer_info").GetArrayLength());
        }

        var malformed = new PlaybackDiagnostics
        {
            WarningHistory = new[] { new EngineNotice("synthetic", "192.0.2.10", "test", "text") },
            Negotiated = new[] { Json("\"not-an-object\""), Json("""{"codec":42,"sample_rate":"fast","host":{"nested":true}}""") },
            ClockStatus = Json("""{"phase":123,"members":"not-an-array","network":5,"mmcss":"bad"}"""),
            PeerInfo = new[] { Json("42"), Json("""{"host":42,"model":false}""") }
        };
        using var bundle = JsonDocument.Parse(DiagnosticExport.Compose("test", "test", null, null, null, malformed));
        var diagnostics = bundle.RootElement.GetProperty("playback_diagnostics");
        Assert.Equal(JsonValueKind.Null, diagnostics.GetProperty("last_fault").ValueKind);
        Assert.Single(diagnostics.GetProperty("warnings").EnumerateArray());
        var negotiated = diagnostics.GetProperty("negotiated");
        Assert.Equal(2, negotiated.GetArrayLength());
        Assert.Equal(JsonValueKind.Null, negotiated[0].GetProperty("codec").ValueKind);
        Assert.Equal(JsonValueKind.Null, negotiated[1].GetProperty("codec").ValueKind);
        Assert.Equal(JsonValueKind.Null, negotiated[1].GetProperty("sample_rate").ValueKind);
        var clock = diagnostics.GetProperty("clock_status");
        Assert.Equal(JsonValueKind.Null, clock.GetProperty("phase").ValueKind);
        Assert.Equal(0, clock.GetProperty("members").GetArrayLength());
        Assert.Equal(JsonValueKind.Null, clock.GetProperty("network").ValueKind);
        Assert.Equal(JsonValueKind.Null, clock.GetProperty("mmcss").ValueKind);
        var peers = diagnostics.GetProperty("peer_info");
        Assert.Equal(2, peers.GetArrayLength());
        Assert.Equal(JsonValueKind.Null, peers[0].GetProperty("model").ValueKind);
        Assert.Equal(JsonValueKind.Null, peers[1].GetProperty("model").ValueKind);
        Assert.Equal(JsonValueKind.Null, peers[1].GetProperty("member").ValueKind);
    }

    private static JsonElement Json(string json)
    {
        using var document = JsonDocument.Parse(json);
        return document.RootElement.Clone();
    }

    [Fact]
    public void Writing_the_bundle_creates_a_timestamped_file()
    {
        var directory = Path.Combine(Path.GetTempPath(), "airflash-diag-" + Guid.NewGuid().ToString("N"));
        try
        {
            var path = DiagnosticExport.Write(directory, "{}");
            Assert.True(File.Exists(path));
            Assert.EndsWith(".json", path);
            Assert.Contains("AirFlash-diagnostics-", Path.GetFileName(path));
        }
        finally { if (Directory.Exists(directory)) Directory.Delete(directory, true); }
    }
}
