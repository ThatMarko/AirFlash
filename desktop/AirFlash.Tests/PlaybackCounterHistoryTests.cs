using System.Text.Json;
using AirFlash.Core;
using Xunit;

namespace AirFlash.Tests;

public sealed class PlaybackCounterHistoryTests
{
    private static readonly DateTimeOffset Receipt = DateTimeOffset.Parse("2026-01-01T00:00:00Z");

    [Fact]
    public void TimelineShiftsAreIndependentOfSilenceAndOnlyTheCountIsCumulative()
    {
        static TransportMetrics Report(int count, long shift) => TransportMetrics.Parse(JsonSerializer.SerializeToElement(new
        {
            sender_late_recoveries = 0, timeline_gap_filled = 0, timeline_reanchored = count,
            timeline_reanchor_shift_us = shift, max_send_lateness_us = 12007,
            members = new[] { new { host = "synthetic-private-host" } }
        }));
        var history = new PlaybackCounterHistory();
        history.Begin(1, 1);
        Assert.Null(history.ObserveTransport(Receipt, Report(0, 0)));
        var first = Report(1, 22007);
        var delta = Assert.Single(history.ObserveTransport(Receipt, first)!);
        Assert.Equal("timeline_reanchored", Assert.Single(delta.Counters!).Key);
        Assert.Equal(1UL, delta.Counters!["timeline_reanchored"]);
        var latest = Report(2, 13000);
        var entries = history.ObserveTransport(Receipt, latest)!;
        Assert.Equal(1UL, Assert.Single(entries[^1].Counters!).Value);
        var warning = EngineNotice.Parse(JsonSerializer.SerializeToElement(new
        {
            code = "timeline_reanchored", channel = "scheduler", late_ms = 12.007, shift_ms = 13.0,
            metadata = "synthetic-private-metadata"
        }));
        var diagnostics = new PlaybackDiagnostics(Transport: latest) { WarningHistory = [warning] };
        var copied = JsonSerializer.SerializeToElement(diagnostics, AppSettings.JsonOptions);
        var json = DiagnosticExport.Compose("test", "test", null, entries, null, diagnostics);
        Assert.DoesNotContain("synthetic-private", json);
        using var doc = JsonDocument.Parse(json);
        var playback = doc.RootElement.GetProperty("playback_diagnostics");
        Assert.Equal(1UL, doc.RootElement.GetProperty("counter_delta_history")[0].GetProperty("counters").Unsigned("timeline_reanchored"));
        foreach (var (root, warnings) in new[] { (copied, "warning_history"), (playback, "warnings") })
        {
            var transport = root.GetProperty("transport");
            Assert.Equal(0, transport.Integer("sender_late_recoveries"));
            Assert.Equal(0, transport.Integer("timeline_gap_filled"));
            Assert.Equal(2, transport.Integer("timeline_reanchored"));
            Assert.Equal(13000, transport.Integer("timeline_reanchor_shift_us"));
            Assert.Equal(12007, transport.Number("max_send_lateness_us"));
            var notice = root.GetProperty(warnings)[0];
            Assert.Equal(12.007, notice.Number("late_ms"));
            Assert.Equal(13, notice.Number("shift_ms"));
        }
    }

    [Theory]
    [InlineData(null, 1234, null)]
    [InlineData(0, 0, null)]
    [InlineData(2, -1, null)]
    [InlineData(2, null, null)]
    [InlineData(2, 0, 0L)]
    [InlineData(2, 1234, 1234L)]
    public void ShiftDurationNeedsAnEventAndAValidMeasurement(int? count, int? raw, long? expected)
    {
        var report = TransportMetrics.Parse(JsonSerializer.SerializeToElement(new
        {
            timeline_reanchored = count, timeline_reanchor_shift_us = raw
        }));
        Assert.Equal((ulong?)count, report.TimelineReanchored);
        Assert.Equal(expected, report.TimelineReanchorShiftUs);
    }

    [Fact]
    public void TimelineTimingFieldsStayScopedAndFinite()
    {
        using var payload = JsonDocument.Parse("""
            {"channel":"scheduler","code":"timeline_reanchored","late_ms":1e400,"shift_ms":8.223,"max_send_lateness_us":1e400}
            """);
        var notice = EngineNotice.Parse(payload.RootElement);
        Assert.Null(notice.LateMs);
        Assert.Equal(8.223, notice.ShiftMs);
        Assert.Null(TransportMetrics.Parse(payload.RootElement).MaxSendLatenessUs);
        var negative = EngineNotice.Parse(JsonSerializer.SerializeToElement(new
        {
            channel = "scheduler", code = "timeline_reanchored", late_ms = -1, shift_ms = -2
        }));
        Assert.Null(negative.LateMs);
        Assert.Null(negative.ShiftMs);
        var other = EngineNotice.Parse(JsonSerializer.SerializeToElement(new
        {
            channel = "feedback", code = "timeline_reanchored", late_ms = 1, shift_ms = 2
        }));
        Assert.Null(other.LateMs);
        Assert.Null(other.ShiftMs);
    }

    [Fact]
    public void SplitRequiresConsistentReadingsAndDoesNotTurnResetsIntoDrops()
    {
        static StreamMetrics Report(long? total, long? live) => StreamMetrics.Parse(JsonSerializer.SerializeToElement(new
        {
            dropped_frames = total, playback_dropped_frames = live, input_rate = 0
        }));
        foreach (var sample in new[] { Report(null, 1), Report(3, null), Report(3, 4), Report(3, -1), Report(-1, 0) })
        {
            Assert.Null(sample.PlaybackDroppedFrames);
            Assert.Null(sample.OutsidePlaybackDroppedFrames);
            Assert.Null(sample.InputRate);
        }
        var history = new PlaybackCounterHistory();
        history.Begin(1, 1);
        Assert.Null(history.ObserveCapture(Receipt, Report(100, 50)));
        Assert.Null(history.ObserveCapture(Receipt, Report(90, 0)));
        Assert.Null(history.ObserveCapture(Receipt, Report(90, null)));
        Assert.Null(history.ObserveCapture(Receipt, Report(90, 5)));
        var split = Assert.Single(history.ObserveCapture(Receipt, Report(98, 8))!).Counters!;
        Assert.Equal(8UL, split["dropped_frames"]);
        Assert.Equal(3UL, split["playback_dropped_frames"]);
        Assert.Equal(5UL, split["outside_playback_dropped_frames"]);
    }

    [Fact]
    public void ExportIncludesCaptureAndResendEvidenceWithoutCopyingRawFormatOrHost()
    {
        static StreamMetrics Capture(int count) => StreamMetrics.Parse(JsonSerializer.SerializeToElement(new
        {
            input_format = "synthetic-private-format", input_rate = 48000, bit_exact = false,
            dropped_frames = 70000 + count, playback_dropped_frames = count, overflow_events = count,
            discontinuities = count, discontinuities_ignored = count, scheduled_silence_frames = count,
            rebinds = count, slips = count, silent_probes = count, rebind_storms = count
        }));
        static TransportMetrics Report(int? failed) => TransportMetrics.Parse(JsonSerializer.SerializeToElement(new
        {
            session_epoch = 1, members = new[] { new { host = "synthetic-private-host",
                media = new { retransmit_send_errors = failed }, health = new { feedback_degraded = true, feedback_rtt_ms = 11 } } }
        }));
        var history = new PlaybackCounterHistory();
        history.Begin(1, 1);
        Assert.Null(history.ObserveCapture(Receipt, Capture(0)));
        var capture = Capture(3);
        var changed = Assert.Single(history.ObserveCapture(Receipt, capture)!);
        Assert.Null(history.ObserveTransport(Receipt, Report(null)));
        Assert.Null(history.ObserveTransport(Receipt, Report(0)));
        var latest = Report(1);
        Assert.True(Assert.Single(latest.Members).FeedbackDegraded);
        var entries = history.ObserveTransport(Receipt, latest)!;
        Assert.Equal(1UL, Assert.Single(entries[^1].Members!).Counters["retransmit_send_errors"]);
        Assert.Null(history.ObserveTransport(Receipt, latest));
        Assert.Null(history.ObserveTransport(Receipt, Report(null)));
        var diagnostics = new PlaybackDiagnostics
        {
            Capture = capture, StreamRate = 44100,
            WarningHistory = [new("clock_frozen", "synthetic-private-host", "clock", "") { ReceivedAt = Receipt }],
            ClockStatus = JsonSerializer.SerializeToElement(new { members = new[] { new
            {
                round_trip_ns = 500000, packets = new { last_rejection = "offset_jump", last_round_trip_ns = -700000 }
            } } })
        };
        var json = DiagnosticExport.Compose("test", "test", null, entries, null, diagnostics);
        Assert.DoesNotContain("synthetic-private", json);
        using var doc = JsonDocument.Parse(json);
        var playback = doc.RootElement.GetProperty("playback_diagnostics");
        var exported = playback.GetProperty("capture");
        Assert.Equal(44100, playback.Integer("stream_rate"));
        var clock = playback.GetProperty("clock_status").GetProperty("members")[0];
        Assert.Equal(500000, clock.Integer("round_trip_ns"));
        Assert.Equal(-700000, clock.GetProperty("packets").Integer("last_rejected_round_trip_ns"));
        Assert.Equal(-700000, clock.GetProperty("packets").Integer("last_round_trip_ns"));
        Assert.True(exported.Boolean("resampled"));
        Assert.Equal(70000, exported.Integer("outside_playback_dropped_frames"));
        Assert.Equal(Receipt, playback.GetProperty("warnings")[0].GetProperty("received_at").GetDateTimeOffset());
        var saved = doc.RootElement.GetProperty("counter_delta_history");
        Assert.Equal(10, changed.Counters!.Count);
        foreach (var pair in changed.Counters)
            Assert.Equal(pair.Value, saved[0].GetProperty("counters").Unsigned(pair.Key));
        Assert.Equal(1, saved[1].GetProperty("members")[0].GetProperty("counters").Integer("retransmit_send_errors"));
    }

    [Fact]
    public void CaptureDeltasRequireConsecutiveAvailableNondecreasingCounters()
    {
        var history = new PlaybackCounterHistory();
        history.Begin(1, 7);
        Assert.Null(history.ObserveCapture(Receipt, new(Underruns: 4, DroppedFrames: 10) { FullyPaddedPackets = 0 }));
        Assert.Null(history.ObserveCapture(Receipt, new(DroppedFrames: 9) { PaddedFrames = 0, FullyPaddedPackets = 0 }));
        var delta = Assert.Single(history.ObserveCapture(Receipt, new(Underruns: 8, DroppedFrames: 9)
        {
            PaddedFrames = ulong.MaxValue,
            FullyPaddedPackets = 1
        })!);
        Assert.Equal(Receipt, delta.ReceivedAt);
        Assert.Equal(1, delta.Attempt);
        Assert.Equal(7, delta.SessionEpoch);
        Assert.Equal(2, delta.Counters!.Count);
        Assert.Equal(ulong.MaxValue, delta.Counters["padded_frames"]);
        Assert.Equal(1UL, delta.Counters["fully_padded_packets"]);
        Assert.Null(history.ObserveCapture(Receipt, new(Underruns: -1, DroppedFrames: 9) { PaddedFrames = ulong.MaxValue, FullyPaddedPackets = 1 }));
        Assert.Null(history.ObserveCapture(Receipt, new(Underruns: 20, DroppedFrames: 9) { PaddedFrames = ulong.MaxValue, FullyPaddedPackets = 1 }));
    }

    [Fact]
    public void TransportComparesUniqueMembersAndRecordsOnlyPositiveDeltas()
    {
        var history = new PlaybackCounterHistory();
        history.Begin(1, null);
        Assert.Null(history.ObserveTransport(Receipt, Transport(7, 2, 3, Member("synthetic-a", 5), Member("synthetic-b", 10))));
        var delta = Assert.Single(history.ObserveTransport(Receipt, Transport(7, 3, 3, Member("synthetic-b", 10), Member("synthetic-a", 7)))!);
        Assert.Equal(7, delta.SessionEpoch);
        Assert.Equal(1UL, Assert.Single(delta.Counters!).Value);
        Assert.Equal("sender_late_recoveries", Assert.Single(delta.Counters!).Key);
        var member = Assert.Single(delta.Members!);
        Assert.Equal(1L, member.Member);
        Assert.Equal(2UL, member.Counters["retransmit_requests"]);
        Assert.Equal(2UL, member.Counters["retransmits_sent"]);
        Assert.DoesNotContain("synthetic-", JsonSerializer.Serialize(delta));
        Assert.Null(history.ObserveTransport(Receipt, Transport(7, 3, 3, Member("synthetic-a", 20), Member("synthetic-a", 30))));
        Assert.Null(history.ObserveTransport(Receipt, Transport(7, 3, 3, Member("synthetic-a", 40))));
    }

    [Fact]
    public void RecordedMemberKeepsItsNumberWhenReportsChangeOrder()
    {
        var history = new PlaybackCounterHistory();
        history.Begin(1, 7);
        history.ObserveTransport(Receipt, Transport(7, 0, 0, Member("synthetic-a", 0), Member("synthetic-b", 0)));
        var first = Assert.Single(history.ObserveTransport(Receipt, Transport(7, 0, 0, Member("synthetic-a", 1), Member("synthetic-b", 0)))!);
        var both = history.ObserveTransport(Receipt, Transport(7, 0, 0, Member("synthetic-b", 1), Member("synthetic-a", 1)))!;
        var a = Assert.Single(first.Members!).Member;
        var b = Assert.Single(both[1].Members!).Member;
        Assert.NotEqual(a, b);
        var latest = history.LatestTransport!.Members;
        Assert.Equal(b, latest.Single(m => m.Host == "synthetic-b").HistoryMemberId);
        Assert.Equal(a, latest.Single(m => m.Host == "synthetic-a").HistoryMemberId);
        Assert.DoesNotContain("synthetic-", JsonSerializer.Serialize(both));

        // Disappearance breaks continuity. Its old number cannot name another host.
        history.ObserveTransport(Receipt, Transport(7, 0, 0, Member("synthetic-b", 1)));
        Assert.Null(history.ObserveTransport(Receipt, Transport(7, 0, 0, Member("synthetic-a", 9))));
        Assert.NotEqual(a, Assert.Single(history.LatestTransport!.Members).HistoryMemberId);

    }

    [Fact]
    public void CopiedDiagnosticsKeepMemberKeysUntilTheirLastDeltaIsEvicted()
    {
        var history = new PlaybackCounterHistory();
        history.Begin(1, 7);
        history.ObserveTransport(Receipt, Transport(7, 0, 0, Member("synthetic-a", 0)));
        var retained = history.ObserveTransport(Receipt, Transport(7, 0, 0, Member("synthetic-a", 1)))!;
        history.ObserveTransport(Receipt, Transport(7, 0, 0, Member("synthetic-b", 3)));
        var diagnostics = new PlaybackDiagnostics(Transport: history.LatestTransport) { CounterDeltaHistory = retained };
        var copied = JsonSerializer.SerializeToElement(diagnostics, AppSettings.JsonOptions);
        Assert.Equal("synthetic-a", copied.GetProperty("counter_history_members").GetProperty("1").GetString());
        Assert.DoesNotContain("synthetic-a", copied.GetProperty("counter_delta_history").GetRawText());

        history.ObserveCapture(Receipt, new(Underruns: 0));
        for (var index = 1; index <= PlaybackCounterHistory.Capacity; index++)
            retained = history.ObserveCapture(Receipt, new(Underruns: index))!;
        copied = JsonSerializer.SerializeToElement(diagnostics with { CounterDeltaHistory = retained }, AppSettings.JsonOptions);
        Assert.False(copied.TryGetProperty("counter_history_members", out _));
    }

    [Fact]
    public void OversizedGroupsRetainSessionChangesWithoutAttributingMemberDeltas()
    {
        var history = new PlaybackCounterHistory();
        history.Begin(1, 7);
        Assert.Null(history.ObserveTransport(Receipt, Transport(7, 0, 0, Member("synthetic-0", 0))));
        var members = Enumerable.Range(0, PlaybackCounterHistory.MemberCapacity + 1)
            .Select(index => Member($"synthetic-{index}", 1)).ToArray();
        var row = Assert.Single(history.ObserveTransport(Receipt, Transport(7, 1, 0, members))!);
        Assert.Equal(1UL, row.Counters!["sender_late_recoveries"]);
        Assert.Null(row.Members);
        Assert.Null(history.ObserveTransport(Receipt, Transport(7, 1, 0, Member("synthetic-0", 3))));
    }

    [Fact]
    public void AttemptAndTransportChangesResetBaselinesAndRetainHistory()
    {
        var history = new PlaybackCounterHistory();
        history.Begin(1, 7);
        Assert.Null(history.ObserveCapture(Receipt, new(Underruns: 4)));
        Assert.Single(history.ObserveCapture(Receipt, new(Underruns: 5))!);
        history.End();
        Assert.Null(history.ObserveCapture(Receipt, new(Underruns: 30)));
        history.Begin(1, 8);
        Assert.Null(history.ObserveCapture(Receipt, new(Underruns: 35)));
        Assert.Null(history.ObserveTransport(Receipt, Transport(8, 9, 0)));
        Assert.Null(history.ObserveTransport(Receipt, Transport(7, 200, 0)));
        Assert.Null(history.ObserveTransport(Receipt, Transport(9, 200, 0)));
        Assert.Null(history.ObserveCapture(Receipt, new(Underruns: 40)));
        history.Begin(2, 7);
        Assert.Null(history.ObserveCapture(Receipt, new(Underruns: 45)));
        var deltas = history.ObserveCapture(Receipt, new(Underruns: 46))!;
        Assert.Equal([1, 2], deltas.Select(delta => delta.Attempt));
        Assert.Equal([7L, 7L], deltas.Select(delta => delta.SessionEpoch!.Value));
    }

    [Fact]
    public void HistoryKeepsOnlyTheMostRecentChangesAndPriorSnapshotsStayStable()
    {
        var history = new PlaybackCounterHistory();
        history.Begin(1, 1);
        Assert.Null(history.ObserveCapture(Receipt, new(Underruns: 0)));
        var first = history.ObserveCapture(Receipt.AddSeconds(1), new(Underruns: 1))!;
        IReadOnlyList<PlaybackCounterDelta> latest = first;
        for (var tick = 2; tick <= PlaybackCounterHistory.Capacity + 1; tick++)
            latest = history.ObserveCapture(Receipt.AddSeconds(tick), new(Underruns: tick))!;
        Assert.Equal(Receipt.AddSeconds(1), Assert.Single(first).ReceivedAt);
        Assert.Equal(PlaybackCounterHistory.Capacity, latest.Count);
        Assert.Equal(Receipt.AddSeconds(2), latest[0].ReceivedAt);
        Assert.All(latest, delta => Assert.Equal(1UL, delta.Counters!["underrun_packets"]));
    }

    private static TransportMetrics Transport(long epoch, long recoveries, long skipped, params MemberTransportMetrics[] members)
        => new(null, recoveries, skipped, null, members, SessionEpoch: epoch);

    private static MemberTransportMetrics Member(string host, long count) => MemberTransportMetrics.Parse(JsonSerializer.SerializeToElement(new
    {
        host, media = new { retransmit_requests = count, retransmits_sent = count, retransmit_expired = 0 }
    }));
}
