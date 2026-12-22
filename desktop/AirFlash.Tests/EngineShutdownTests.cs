using System.Collections.Concurrent;
using System.Diagnostics;
using AirFlash.Core;
using Xunit;
namespace AirFlash.Tests;

// These tests deliberately block child-process pipes and measure wall-clock deadlines.
[CollectionDefinition("Engine shutdown", DisableParallelization = true)]
public sealed class EngineShutdownCollection { }

[Collection("Engine shutdown")]
public sealed class EngineShutdownTests
{
    private static ProcessEngineConnection Open(string mode, ConcurrentQueue<string> log)
        => new(FakeEngineProcess.StartInfo(mode), log.Enqueue);
    private static async Task Hello(ProcessEngineConnection connection)
    {
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(8));
        await connection.SendAsync("shutdown", "hello", null, timeout.Token);
        Assert.Equal("hello", (await connection.ReadAsync(timeout.Token))?.Text("event"));
    }
    [Fact]
    public async Task ShutdownDrainsLargeFinalOutputAndRepeatedDisposeSharesOneCleanup()
    {
        var log = new ConcurrentQueue<string>();
        await using var connection = Open("drain", log);
        await Hello(connection);
        await connection.SendAsync("shutdown", "stop", null, CancellationToken.None);
        var watch = Stopwatch.StartNew();
        var first = connection.DisposeAsync().AsTask();
        var second = connection.DisposeAsync().AsTask();
        Assert.Same(first, second);
        await first.WaitAsync(TimeSpan.FromSeconds(4));
        Assert.True(watch.Elapsed < TimeSpan.FromSeconds(3));
        Assert.Contains(log, line => line.Contains("process-exit code=0"));
        Assert.DoesNotContain(log, line => line.Contains("deadline exceeded"));
    }
    [Theory]
    [InlineData(0)]
    [InlineData(1100)]
    public async Task AnUnresponsiveEngineSharesTheStopDeadlineWithDispose(int beforeDisposeMs)
    {
        var log = new ConcurrentQueue<string>();
        await using var connection = Open("unresponsive", log);
        await Hello(connection);
        var watch = Stopwatch.StartNew();
        await connection.SendAsync("shutdown", "stop", null, CancellationToken.None);
        await Task.Delay(beforeDisposeMs);
        await connection.DisposeAsync().AsTask().WaitAsync(TimeSpan.FromSeconds(4));
        Assert.True(watch.Elapsed < TimeSpan.FromSeconds(3), watch.Elapsed.ToString());
        Assert.Single(log, line => line.Contains("deadline exceeded"));
    }
    [Fact]
    public async Task ShutdownCancelsAnOutstandingProtocolReadBeforeDraining()
    {
        var log = new ConcurrentQueue<string>();
        await using var connection = Open("drain", log);
        await Hello(connection);
        var pending = connection.ReadAsync(CancellationToken.None).AsTask();
        await connection.DisposeAsync().AsTask().WaitAsync(TimeSpan.FromSeconds(4));
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => pending);
        Assert.Contains(log, line => line.Contains("process-exit code=0"));
        Assert.DoesNotContain(log, line => line.Contains("deadline exceeded"));
    }
    [Fact]
    public async Task ShutdownInterruptsAWritingCommandWithoutWaitingForStdinToDrain()
    {
        var log = new ConcurrentQueue<string>();
        await using var connection = Open("unresponsive", log);
        await Hello(connection);
        await connection.SendAsync("shutdown", "start", null, CancellationToken.None);
        var pending = connection.SendAsync("shutdown", "set_now_playing", new { text = new string('x', 131072) }, CancellationToken.None);
        Assert.False(pending.IsCompleted);
        var queued = connection.SendAsync("shutdown", "set_volume", null, CancellationToken.None);
        Assert.False(queued.IsCompleted);
        var disposal = connection.DisposeAsync().AsTask();
        Assert.Same(disposal, connection.DisposeAsync().AsTask());
        await disposal.WaitAsync(TimeSpan.FromSeconds(4));
        var failure = await Record.ExceptionAsync(() => pending);
        Assert.True(failure is IOException or ObjectDisposedException, failure?.ToString());
        await Assert.ThrowsAsync<ObjectDisposedException>(() => queued);
        await Assert.ThrowsAsync<ObjectDisposedException>(() =>
            connection.SendAsync("shutdown", "start", null, CancellationToken.None));
        Assert.Single(log, line => line.Contains("deadline exceeded"));
    }
    [Fact]
    public async Task ShutdownRetainsExitedProcessUntilItsInputWriterSettles()
    {
        var log = new ConcurrentQueue<string>();
        await using var connection = Open("exit:0", log);
        await Hello(connection);
        // Keep ownership past process exit, even when the OS completes pipe I/O immediately.
        var writer = (SemaphoreSlim)typeof(ProcessEngineConnection).GetField("_writer",
            System.Reflection.BindingFlags.Instance | System.Reflection.BindingFlags.NonPublic)!.GetValue(connection)!;
        await writer.WaitAsync();
        try
        {
            var failure = await Assert.ThrowsAsync<EngineShutdownException>(() =>
                connection.DisposeAsync().AsTask().WaitAsync(TimeSpan.FromSeconds(5)));
            Assert.Same(connection, failure.Connection);
            Assert.IsType<TimeoutException>(failure.InnerException);
        }
        finally { writer.Release(); }
        await connection.DisposeAsync().AsTask().WaitAsync(TimeSpan.FromSeconds(4));
        Assert.Single(log, line => line.Contains("process-exit code=0"));
    }
    [Fact]
    public async Task AFailedEngineExitStillReleasesItsPipes()
    {
        var log = new ConcurrentQueue<string>();
        await using var connection = Open("exit:7", log);
        await Hello(connection);
        await connection.SendAsync("shutdown", "stop", null, CancellationToken.None);
        await connection.DisposeAsync().AsTask().WaitAsync(TimeSpan.FromSeconds(4));
        Assert.Equal(7, connection.ExitCode);
        Assert.Contains(log, line => line.Contains("process-exit code=7"));
    }
    [Fact]
    public async Task FailedProcessExposesExitCodeAtEof()
    {
        var log = new ConcurrentQueue<string>();
        await using var connection = Open("exit:7", log);
        await Hello(connection);
        await connection.SendAsync("shutdown", "stop", null, CancellationToken.None);
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(8));
        Assert.Null(await connection.ReadAsync(timeout.Token));
        Assert.Equal(7, connection.ExitCode);
        Assert.Contains(log, line => line.Contains("process-exit code=7"));
        await connection.DisposeAsync().AsTask().WaitAsync(TimeSpan.FromSeconds(4));
        Assert.Equal(7, connection.ExitCode);
    }
}
