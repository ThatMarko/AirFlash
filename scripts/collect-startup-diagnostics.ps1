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
                $null = $killer.StandardOutput.ReadToEndAsync()
                $null = $killer.StandardError.ReadToEndAsync()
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
$process = New-Object Diagnostics.Process
$process.StartInfo = New-Object Diagnostics.ProcessStartInfo
$process.StartInfo.FileName = $exe
$process.StartInfo.Arguments = '--compat-check --output "' + $rawOutput + '"'
$process.StartInfo.UseShellExecute = $false
$process.StartInfo.CreateNoWindow = $true
$process.StartInfo.RedirectStandardOutput = $true
$process.StartInfo.RedirectStandardError = $true
# Some launchers inherit both Path and PATH. Framework's lazy StringDictionary
# initialization throws on these Windows-equivalent names, leaving it partial.
try { $childEnvironment = $process.StartInfo.get_EnvironmentVariables() }
catch {
    if ($_.Exception.InnerException -isnot [ArgumentException]) { throw }
    $childEnvironment = $process.StartInfo.get_EnvironmentVariables()
    $childEnvironment.Clear()
    foreach ($entry in [Environment]::GetEnvironmentVariables().GetEnumerator()) {
        $childEnvironment[$entry.Key] = $entry.Value
    }
}
$childEnvironment['DOTNET_HOST_TRACE'] = '1'
$childEnvironment['DOTNET_HOST_TRACEFILE'] = $rawTrace
$childEnvironment['DOTNET_HOST_TRACE_VERBOSITY'] = '4'
$childEnvironment['COREHOST_TRACE'] = '1'
$childEnvironment['COREHOST_TRACEFILE'] = $rawTrace
$childEnvironment['COREHOST_TRACE_VERBOSITY'] = '4'
try {
    if (-not $process.Start()) { throw 'Process.Start returned false.' }
    $null = $process.StandardOutput.ReadToEndAsync()
    $null = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit($TimeoutSeconds * 1000)) {
        $report.launch = @{ timed_out = $true; timeout_seconds = $TimeoutSeconds }
        # Only this owned diagnostic process and its owned engine may be terminated.
        $termination = Stop-OwnedDiagnosticProcessTree -Process $process -TaskKillPath $TaskKillPath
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
} finally { $process.Dispose() }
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
