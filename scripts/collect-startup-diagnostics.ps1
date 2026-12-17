# Windows PowerShell 5.1 compatible. No elevation, SDK, Python or installed .NET needed.
param(
    [Parameter(Mandatory = $true)][string]$Executable,
    [string]$OutputDirectory = (Join-Path $env:USERPROFILE 'Desktop'),
    [ValidateRange(5,120)][int]$TimeoutSeconds = 30,
    [string]$TaskKillPath = ''
)
$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path -LiteralPath $Executable).Path
$root = [IO.Path]::GetFullPath($OutputDirectory)
$directory = Join-Path $root ('AirFlash-diagnostics-' + (Get-Date -Format 'yyyyMMdd-HHmmss') + '-' + [Guid]::NewGuid().ToString('N').Substring(0,8))
New-Item -ItemType Directory -Path $directory -Force | Out-Null
$started = Get-Date
function Protect-Text([string]$Text) {
    if (-not $Text) { return '' }
    # JSON encodes backslashes; redact both plain and serialized path forms.
    foreach ($path in @($env:USERPROFILE, $env:APPDATA, $env:LOCALAPPDATA, $directory)) {
        if ($path) {
            $Text = $Text -replace [regex]::Escape($path.Replace('\','\\')), '[user-path]'
            $Text = $Text -replace [regex]::Escape($path), '[user-path]'
        }
    }
    $Text = $Text -replace '"[^"\r\n]*[A-Za-z]:[\\/][^"\r\n]*"', '"[user-path]"'
    $Text = $Text -replace '(?<![A-Za-z0-9])[A-Za-z]:\\[^\s"''<>|]+', '[user-path]'
    $Text = $Text -replace '(?<![A-Za-z0-9])\\\\[^\s"''<>|]+', '[user-path]'
    $Text = $Text -replace '(?<![A-Za-z0-9])/(?:srv|var|etc|opt|home|Users|tmp|private|root|mnt)/[^\s"''<>|]+', '[user-path]'
    $key = '(?:(?:access|api|private|public|session|client|refresh|secret|auth|oauth|bearer|user|account|pairing|setup|service)[_-]?)?(?:tokens?|keys?|secrets?|passwords?|passwd|pwd|passcodes?|pins?|pincodes?|passphrases?|credentials?|cookie|authorization)|(?:pairing|setup)[_-]?code'
    $Text = $Text -replace ('(?i)(?<!["''])\b(Authorization|Proxy-Authorization|Cookie|Set-Cookie)\s*:\s*[^\r\n"\x27]+'), '$1: [redacted]'
    $Text = $Text -replace ('(?i)("(?:' + $key + ')"\s*:\s*)("(?:\\.|[^"\\])*"|[0-9]+)'), '$1"[redacted]"'
    $Text = $Text -replace ('(?i)(?<![A-Za-z0-9])(' + $key + ')\s*[:=]\s*("[^"\r\n]*"|[^\s,;"\x27]+)'), '$1=[redacted]'
    $Text = $Text -replace '(?i)\b(Bearer|Basic|Digest|Negotiate|NTLMSSP?|OAuth2?)\s+[^\s,;"'']+', '$1 [redacted]'
    $Text = $Text -replace '\b(?:[0-9A-Fa-f]{2}[:-]){5}[0-9A-Fa-f]{2}\b', '[redacted]'
    $Text = $Text -replace '\b[0-9A-Fa-f]{12}\b', '[redacted]'
    $Text = $Text -replace '(?i)(?<![0-9A-Fa-f:])::ffff:(?:25[0-5]|2[0-4]\d|1?\d?\d)(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){3}\b', '[redacted]'
    $Text = $Text -replace '\b(?:25[0-5]|2[0-4]\d|1?\d?\d)(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){3}\b', '[redacted]'
    $Text = $Text -replace '(?<![0-9A-Fa-f:])(?:[0-9A-Fa-f]{1,4})?::(?:[0-9A-Fa-f]{1,4}(?::[0-9A-Fa-f]{1,4}){0,5})?(?![0-9A-Fa-f:])(?:%[0-9A-Za-z_.-]+)?', '[redacted]'
    $Text = $Text -replace '(?<![0-9A-Fa-f:])[0-9A-Fa-f]{0,4}(?::[0-9A-Fa-f]{0,4}){3,7}(?![0-9A-Fa-f:])(?:%[0-9A-Za-z_.-]+)?', '[redacted]'
    return $Text
}
function Write-ProtectedJson($Value, [string]$Path) {
    $json = Protect-Text ($Value | ConvertTo-Json -Depth 15)
    [IO.File]::WriteAllText($Path, $json, (New-Object Text.UTF8Encoding($false)))
}
function Read-Bounded([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return '' }
    $reader = New-Object IO.StreamReader($Path)
    try { $buffer = New-Object char[] 262144; $count = $reader.ReadBlock($buffer,0,$buffer.Length); if ($count -eq 0) { return '' }; return Protect-Text (-join $buffer[0..($count-1)]) }
    finally { $reader.Dispose() }
}
function Get-Sha256([string]$Path) {
    $stream = [IO.File]::OpenRead($Path)
    $hash = [Security.Cryptography.SHA256]::Create()
    try { return [BitConverter]::ToString($hash.ComputeHash($stream)).Replace('-','').ToLowerInvariant() }
    finally { $stream.Dispose(); $hash.Dispose() }
}
function Stop-OwnedDiagnosticProcessTree([Diagnostics.Process]$Process, [int]$WaitMilliseconds = 5000, [string]$TaskKillPath = '') {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    if (-not $TaskKillPath -and $env:SystemRoot) {
        $TaskKillPath = Join-Path $env:SystemRoot 'System32\taskkill.exe'
    }
    try { if ($Process.HasExited) { return 'HostOnlyTerminated' } }
    catch { return 'Failed' }
    try { $ownedProcessId = $Process.Id } catch { return 'Failed' }
    $taskKillExitCode = $null
    $killer = $null
    try {
        $fallbackReserve = [int][Math]::Min(1000, [Math]::Max(250, [int]($WaitMilliseconds / 4)))
        $taskKillBudget = [int][Math]::Max([long]0, [long]$WaitMilliseconds - $fallbackReserve - $clock.ElapsedMilliseconds)
        if ($taskKillBudget -gt 0 -and $TaskKillPath) {
            $startInfo = New-Object Diagnostics.ProcessStartInfo
            $startInfo.FileName = $TaskKillPath
            $startInfo.Arguments = '/PID ' + $ownedProcessId + ' /T /F'
            $startInfo.UseShellExecute = $false
            $startInfo.CreateNoWindow = $true
            $startInfo.RedirectStandardOutput = $true
            $startInfo.RedirectStandardError = $true
            $killer = New-Object Diagnostics.Process
            $killer.StartInfo = $startInfo
            if ($killer.Start()) {
                $null = $killer.StandardOutput.BaseStream.CopyToAsync([IO.Stream]::Null)
                $null = $killer.StandardError.BaseStream.CopyToAsync([IO.Stream]::Null)
                $taskKillBudget = [int][Math]::Max([long]0, [long]$WaitMilliseconds - $fallbackReserve - $clock.ElapsedMilliseconds)
                if ($taskKillBudget -gt 0 -and $killer.WaitForExit($taskKillBudget)) {
                    try { $taskKillExitCode = $killer.ExitCode } catch { $taskKillExitCode = $null }
                } else {
                    try { if (-not $killer.HasExited) { $killer.Kill() } } catch { }
                    $killWait = [int][Math]::Min(100, [Math]::Max([long]0, [long]$WaitMilliseconds - $clock.ElapsedMilliseconds))
                    if ($killWait -gt 0) { try { $null = $killer.WaitForExit($killWait) } catch { } }
                }
            }
        }
    } catch { }
    finally {
        if ($null -ne $killer) {
            try { $killer.Dispose() } catch { }
        }
    }
    if ($taskKillExitCode -eq 0) {
        try {
            $remaining = [int][Math]::Max([long]0, [long]$WaitMilliseconds - $clock.ElapsedMilliseconds)
            if ($Process.WaitForExit($remaining)) { return 'TreeTerminated' }
        } catch { }
    }
    try {
        if (-not $Process.HasExited) { $Process.Kill() }
        $remaining = [int][Math]::Max([long]0, [long]$WaitMilliseconds - $clock.ElapsedMilliseconds)
        if ($remaining -gt 0) {
            if ($Process.WaitForExit($remaining)) { return 'HostOnlyTerminated' }
        } else {
            try { if ($Process.HasExited) { return 'HostOnlyTerminated' } } catch { }
        }
    } catch { }
    try { if ($Process.HasExited) { return 'HostOnlyTerminated' } } catch { }
    return 'Failed'
}
$os = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
$info = [Diagnostics.FileVersionInfo]::GetVersionInfo($exe)
$report = [ordered]@{
    schema = 1; started_utc = $started.ToUniversalTime().ToString('o')
    os = @{ build = $os.CurrentBuildNumber; ubr = $os.UBR; display_version = $os.DisplayVersion; edition = $os.EditionID
        os_architecture = $(if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }); collector_architecture = $env:PROCESSOR_ARCHITECTURE }
    application = @{ version = $info.FileVersion; sha256 = (Get-Sha256 $exe) }
    requirement = 'Windows 10 1809 / build 17763 or later, x64'
    qualification = 'Win10 discovery, pairing and playback require user verification.'
    launch = @{}; events = @(); diagnostics_error = @()
}
$rawOutput = Join-Path $directory 'compat.raw'
$rawTrace = Join-Path $directory 'host.raw'
# Process.Start in Windows PowerShell passes inheritable handles even when
# stdout and stderr are redirected. A surviving grandchild can then hold the
# caller's pipes open past the timeout. The compatibility host uses files only.
function Start-DiagnosticHost {
    if (-not ('AirFlash.DiagnosticHost' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.Collections;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

namespace AirFlash {
    public sealed class DiagnosticHost : IDisposable {
        [StructLayout(LayoutKind.Sequential)]
        private struct StartupInfo {
            public int Size;
            public IntPtr Reserved, Desktop, Title;
            public int X, Y, Width, Height, Columns, Rows, Fill, Flags;
            public short ShowWindow, ReservedLength;
            public IntPtr ReservedData, Input, Output, Error;
        }
        [StructLayout(LayoutKind.Sequential)]
        private struct ProcessInfo {
            public IntPtr Process, Thread;
            public int Id, ThreadId;
        }
        [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
        private static extern bool CreateProcess(string application, StringBuilder command,
            IntPtr processSecurity, IntPtr threadSecurity, bool inheritHandles, uint flags,
            string environment, string directory, ref StartupInfo startup, out ProcessInfo result);
        [DllImport("kernel32.dll", SetLastError=true)]
        private static extern uint WaitForSingleObject(SafeWaitHandle process, uint milliseconds);
        [DllImport("kernel32.dll", SetLastError=true)]
        private static extern bool GetExitCodeProcess(SafeWaitHandle process, out int code);
        [DllImport("kernel32.dll")]
        private static extern bool CloseHandle(IntPtr handle);

        private readonly SafeWaitHandle handle;
        public readonly int Id;
        public DiagnosticHost(string exe, string output, string trace) {
            var variables = new SortedDictionary<string,string>(StringComparer.OrdinalIgnoreCase);
            foreach (DictionaryEntry item in Environment.GetEnvironmentVariables())
                variables[(string)item.Key] = (string)item.Value;
            foreach (var prefix in new[] { "DOTNET_HOST_TRACE", "COREHOST_TRACE" }) {
                variables[prefix] = "1";
                variables[prefix + "FILE"] = trace;
                variables[prefix + "_VERBOSITY"] = "4";
            }
            var block = new StringBuilder();
            foreach (var item in variables)
                block.Append(item.Key).Append('=').Append(item.Value).Append('\0');
            var startup = new StartupInfo { Size = Marshal.SizeOf(typeof(StartupInfo)) };
            var command = new StringBuilder("\"" + exe + "\" --compat-check --output \"" + output + "\"");
            ProcessInfo info;
            const uint NoWindow = 0x08000000, UnicodeEnvironment = 0x400;
            if (!CreateProcess(exe, command, IntPtr.Zero, IntPtr.Zero, false,
                    NoWindow | UnicodeEnvironment, block.Append('\0').ToString(), null, ref startup, out info))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            CloseHandle(info.Thread);
            handle = new SafeWaitHandle(info.Process, true);
            Id = info.Id;
        }
        public bool WaitForExit(uint milliseconds) {
            switch (WaitForSingleObject(handle, milliseconds)) {
                case 0: return true;
                case 258: return false;
                default: throw new Win32Exception(Marshal.GetLastWin32Error());
            }
        }
        public int ExitCode {
            get {
                int code;
                if (!GetExitCodeProcess(handle, out code)) throw new Win32Exception(Marshal.GetLastWin32Error());
                return code;
            }
        }
        public void Dispose() { handle.Dispose(); }
    }
}
'@
    }
    return [AirFlash.DiagnosticHost]::new($exe, $rawOutput, $rawTrace)
}
$process = $null
try {
    $process = Start-DiagnosticHost
    if (-not $process.WaitForExit($TimeoutSeconds * 1000)) {
        $report.launch = @{ timed_out = $true; timeout_seconds = $TimeoutSeconds }
        # Only this owned diagnostic process and its owned engine may be terminated.
        try {
            # Keep the original handle open throughout cleanup to prevent PID reuse.
            $target = [Diagnostics.Process]::GetProcessById($process.Id)
            try { $termination = Stop-OwnedDiagnosticProcessTree -Process $target -TaskKillPath $TaskKillPath }
            finally { $target.Dispose() }
        } catch {
            $termination = if ($process.WaitForExit(0)) { 'HostOnlyTerminated' } else { 'Failed' }
        }
        if ($termination -eq 'TreeTerminated') {
            $report.launch['terminated'] = $true
            $report.launch['termination'] = 'tree'
            $report.diagnostics_error += 'The diagnostic process timed out; its owned process tree was terminated.'
        } elseif ($termination -eq 'HostOnlyTerminated') {
            $report.launch['terminated'] = $false
            $report.launch['termination'] = 'host_only'
            $report.diagnostics_error += 'The diagnostic process timed out; the owned host process is no longer running, but its child processes, if any, are not confirmed terminated. Collect again after closing its child engine, if any.'
        } else {
            $report.launch['terminated'] = $false
            $report.launch['termination'] = 'failed'
            $report.diagnostics_error += 'The diagnostic process timed out and did not terminate within 5 seconds. Collect again after closing it and its child engine, if any.'
        }
    } else { $report.launch = @{ exit_code = $process.ExitCode; exit_code_hex = ('0x{0:X8}' -f $process.ExitCode) } }
} catch {
    $launchError = $_.Exception
    while ($launchError.InnerException) { $launchError = $launchError.InnerException }
    $report.launch = @{ error = (Protect-Text $launchError.Message); hresult = ('0x{0:X8}' -f $launchError.HResult) }
    if ($launchError -is [ComponentModel.Win32Exception]) { $report.launch.win32_error = $launchError.NativeErrorCode }
} finally { if ($process) { $process.Dispose() } }
try {
    if (Test-Path -LiteralPath $rawOutput) {
        $text = Read-Bounded $rawOutput
        [IO.File]::WriteAllText((Join-Path $directory 'compatibility.json'), $text, (New-Object Text.UTF8Encoding($false)))
    }
    if (Test-Path -LiteralPath $rawTrace) {
        [IO.File]::WriteAllText((Join-Path $directory 'host-trace.txt'), (Read-Bounded $rawTrace), (New-Object Text.UTF8Encoding($false)))
    }
    $logFile = Join-Path $directory ('compat-logs\logs\wpf-' + (Get-Date -Format 'yyyy-MM-dd') + '.log')
    if (Test-Path -LiteralPath $logFile) {
        # The compat-check process has its own log directory; normal sessions cannot write here.
        [IO.File]::WriteAllText((Join-Path $directory 'startup-log.txt'), (Read-Bounded $logFile), (New-Object Text.UTF8Encoding($false)))
    }
    $events = @(Get-WinEvent -FilterHashtable @{ LogName = 'Application'; StartTime = $started; Id = @(1000,1001,1026) } -MaxEvents 30 -ErrorAction SilentlyContinue |
        Where-Object { $_.Message -match 'AirFlash|airflash-engine' } |
        ForEach-Object { @{ time_utc = $_.TimeCreated.ToUniversalTime().ToString('o'); id = $_.Id; provider = $_.ProviderName; message = (Protect-Text $_.Message) } })
    $report.events = $events
} catch { $report.diagnostics_error += Protect-Text $_.Exception.Message }
finally {
    # Never include raw trace/output, credentials or configuration in the archive.
    foreach ($file in @($rawOutput,$rawTrace)) { if (Test-Path -LiteralPath $file) { Remove-Item -LiteralPath $file -Force } }
    $privateLogs = [IO.Path]::GetFullPath((Join-Path $directory 'compat-logs'))
    if ([IO.Path]::GetDirectoryName($privateLogs) -ne $directory) { throw 'Unsafe diagnostic cleanup path.' }
    if (Test-Path -LiteralPath $privateLogs) { Remove-Item -LiteralPath $privateLogs -Recurse -Force }
}
Write-ProtectedJson $report (Join-Path $directory 'report.json')
$zip = $directory + '.zip'
Add-Type -AssemblyName System.IO.Compression.FileSystem
[IO.Compression.ZipFile]::CreateFromDirectory($directory, $zip)
Write-Output ('Diagnostic report: ' + $zip)
