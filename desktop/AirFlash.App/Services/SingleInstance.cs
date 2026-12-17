using System.IO.Pipes;
using System.Security.Principal;
namespace AirFlash.App.Services;

public sealed class SingleInstance : IAsyncDisposable
{
    private static readonly TimeSpan InitialRetryDelay = TimeSpan.FromMilliseconds(200);
    private static readonly TimeSpan MaximumRetryDelay = TimeSpan.FromSeconds(2);
    private static readonly TimeSpan RetryLogInterval = TimeSpan.FromSeconds(30);
    private readonly Mutex _mutex;
    private readonly string _pipeName;
    private readonly CancellationTokenSource _stop = new();
    private Task? _server;
    public bool IsOwner { get; }
    public SingleInstance(string? isolatedSuffix = null)
    {
        var suffix = WindowsIdentity.GetCurrent().User?.Value ?? Environment.UserName;
        _pipeName = "AirFlash.Wpf." + suffix + (isolatedSuffix is null ? "" : "." + isolatedSuffix);
        _mutex = new(true, @"Local\" + _pipeName, out var created);
        IsOwner = created;
    }
    public async Task NotifyExistingAsync()
    {
        using var pipe = new NamedPipeClientStream(".", _pipeName, PipeDirection.Out, PipeOptions.Asynchronous);
        await pipe.ConnectAsync(3000); await pipe.WriteAsync(new byte[] { 1 }); await pipe.FlushAsync();
    }
    public void Listen(Action activate) => _server = Task.Run(async () =>
    {
        var delay = InitialRetryDelay;
        var lastLog = DateTime.MinValue;
        while (!_stop.IsCancellationRequested)
        {
            try
            {
                await using var pipe = new NamedPipeServerStream(_pipeName, PipeDirection.In, 1, PipeTransmissionMode.Byte, PipeOptions.Asynchronous | PipeOptions.CurrentUserOnly);
                await pipe.WaitForConnectionAsync(_stop.Token);
                var input = new byte[1];
                if (await pipe.ReadAsync(input, _stop.Token) == 1)
                {
                    try { activate(); }
                    catch (Exception error) { LogThrottled(error, ref lastLog); }
                }
                delay = InitialRetryDelay;
                continue;
            }
            catch (OperationCanceledException) when (_stop.IsCancellationRequested) { break; }
            catch (Exception error) when (!_stop.IsCancellationRequested
                && error is IOException or UnauthorizedAccessException or OperationCanceledException
                    or ObjectDisposedException)
            {
                LogThrottled(error, ref lastLog);
            }
            try { await Task.Delay(delay, _stop.Token); }
            catch (OperationCanceledException) when (_stop.IsCancellationRequested) { break; }
            var next = delay.TotalMilliseconds * 2;
            delay = next >= MaximumRetryDelay.TotalMilliseconds ? MaximumRetryDelay : TimeSpan.FromMilliseconds(next);
        }
    });
    private static void LogThrottled(Exception error, ref DateTime lastLog)
    {
        var now = DateTime.UtcNow;
        if (lastLog == DateTime.MinValue || now - lastLog >= RetryLogInterval)
        {
            lastLog = now;
            AppPaths.Log(error.ToString());
        }
    }
    public async ValueTask DisposeAsync()
    {
        try
        {
            await _stop.CancelAsync();
            if (_server is not null) await _server;
        }
        finally
        {
            if (IsOwner) _mutex.ReleaseMutex();
            _mutex.Dispose();
            _stop.Dispose();
        }
    }
}
