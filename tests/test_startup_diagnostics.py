"""Exercise the collector with synthetic OS/events and disposable profile paths."""

import hashlib
import json
import os
import shutil
import subprocess
import zipfile
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts/collect-startup-diagnostics.ps1"
POWERSHELL = shutil.which("powershell.exe")
pytestmark = pytest.mark.skipif(POWERSHELL is None, reason="Windows PowerShell 5.1 required")

SYNTHETIC_DIAGNOSTIC_SOURCE = r"""
using System;
using System.Diagnostics;
using System.IO;
using System.Threading;

public static class Program
{
    public static int Main(string[] args)
    {
        string pidFile = Environment.GetEnvironmentVariable("AIRFLASH_SYNTHETIC_PID_FILE");
        if (String.IsNullOrEmpty(pidFile))
        {
            if (args.Length != 3 || args[0] != "--compat-check" || args[1] != "--output") return 11;
            string trace = Environment.GetEnvironmentVariable("DOTNET_HOST_TRACEFILE");
            if (trace != Environment.GetEnvironmentVariable("COREHOST_TRACEFILE")) return 12;
            if (Environment.GetEnvironmentVariable("AIRFLASH_FIXTURE_VALUE") != "café") return 13;
            File.WriteAllText(trace, "synthetic trace");
            File.WriteAllText(args[2], "{\"ok\":true}");
            return 17;
        }
        if (args.Length == 1 && args[0] == "--child")
        {
            Thread.Sleep(60000);
            return 0;
        }
        ProcessStartInfo startInfo = new ProcessStartInfo();
        startInfo.FileName = typeof(Program).Assembly.Location;
        startInfo.Arguments = "--child";
        startInfo.UseShellExecute = false;
        startInfo.CreateNoWindow = true;
        using (Process child = Process.Start(startInfo))
        {
            string pids = Process.GetCurrentProcess().Id + " " + child.Id;
            File.WriteAllText(pidFile, pids);
            Thread.Sleep(60000);
        }
        return 0;
    }
}
"""

SYNTHETIC_TASKKILL_SOURCE = r"""
using System;
using System.IO;
using System.Threading;

public static class Program
{
    public static int Main()
    {
        string marker = Environment.GetEnvironmentVariable("AIRFLASH_DIAGNOSTIC_TASKKILL_MARKER");
        if (!string.IsNullOrEmpty(marker)) File.WriteAllText(marker, "ran");
        int delay = 0;
        string delayText = Environment.GetEnvironmentVariable(
            "AIRFLASH_DIAGNOSTIC_TASKKILL_DELAY_MS");
        int.TryParse(delayText, out delay);
        if (delay > 0) Thread.Sleep(delay);
        int code = 1;
        string exitText = Environment.GetEnvironmentVariable(
            "AIRFLASH_DIAGNOSTIC_TASKKILL_EXIT");
        int.TryParse(exitText, out code);
        return code;
    }
}
"""

COMPILE_SYNTHETIC_EXECUTABLE = r"""
$ErrorActionPreference = 'Stop'
$source = [IO.File]::ReadAllText($env:AIRFLASH_SYNTHETIC_SOURCE_PATH)
$compileArguments = @{
    TypeDefinition = $source
    Language = 'CSharp'
    OutputAssembly = $env:AIRFLASH_SYNTHETIC_EXE
    OutputType = 'ConsoleApplication'
}
Add-Type @compileArguments
if (-not (Test-Path -LiteralPath $env:AIRFLASH_SYNTHETIC_EXE)) {
    throw 'Synthetic executable was not created.'
}
"""

VERIFY_PROCESSES_GONE = r"""
$ErrorActionPreference = 'Stop'
foreach ($childPid in ($env:AIRFLASH_DIAGNOSTIC_PIDS -split '\s+')) {
    if (Get-Process -Id ([int]$childPid) -ErrorAction SilentlyContinue) {
        throw "Synthetic process $childPid is still running."
    }
}
"""

COLLECTOR_HARNESS = r"""
$ErrorActionPreference = 'Stop'
$env:PROCESSOR_ARCHITECTURE = 'AMD64'
$env:PROCESSOR_ARCHITEW6432 = ''
$global:diagnosticCalls = [Collections.Generic.List[string]]::new()
function global:Get-ItemProperty {
    [CmdletBinding()]
    param([string]$Path)
    if ($Path -cne 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion') {
        throw 'Unexpected synthetic registry request.'
    }
    $global:diagnosticCalls.Add('synthetic-os')
    [pscustomobject]@{ CurrentBuildNumber='17763'; UBR=123; DisplayVersion='Synthetic';
        EditionID='FixtureOnly' }
}
function global:Get-WinEvent {
    [CmdletBinding()]
    param([hashtable]$FilterHashtable, [int]$MaxEvents)
    if ($FilterHashtable.LogName -cne 'Application' -or $MaxEvents -ne 30) {
        throw 'Unexpected synthetic event request.'
    }
    $global:diagnosticCalls.Add('synthetic-events')
    [pscustomobject]@{ TimeCreated=[DateTime]::Parse('2026-01-01T00:00:00Z').ToUniversalTime();
        Id=1000; ProviderName='AirFlashFixture'
        Message=('AirFlash synthetic failure ' + $env:USERPROFILE) }
}
$root = [IO.Path]::GetFullPath($env:AIRFLASH_DIAGNOSTIC_TEST_ROOT)
$callsPath = Join-Path $root 'service-calls.json'
if (-not [IO.Path]::IsPathRooted($env:AIRFLASH_DIAGNOSTIC_TEST_ROOT) -or
    [IO.Path]::GetDirectoryName($callsPath) -cne $root) { throw 'Invalid fixture output boundary.' }
try {
    if ($env:AIRFLASH_DIAGNOSTIC_MODE -ceq 'validate-mocks') {
        $null = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
        $null = Get-WinEvent -FilterHashtable @{LogName='Application'} -MaxEvents 30
    } else {
        # Fail before invoking the collector if a future implementation bypasses
        # the unqualified service calls intercepted by this fixture.
        $tokens=$null; $errors=$null
        $ast=[Management.Automation.Language.Parser]::ParseFile(
            $env:AIRFLASH_DIAGNOSTIC_TEST_SCRIPT,[ref]$tokens,[ref]$errors)
        if ($errors.Count) { throw $errors[0] }
        $services=@($ast.FindAll({param($node)
            $node -is [Management.Automation.Language.CommandAst] -and
            $node.GetCommandName() -match '(?:^|\\)(?:Get-ItemProperty|Get-WinEvent)$'
        },$true))
        if ($services.Count -ne 2 -or @($services | Where-Object {
            $_.GetCommandName() -cnotin @('Get-ItemProperty','Get-WinEvent')
        }).Count) { throw 'Collector service boundary changed; review fixture before execution.' }
        $executable = Join-Path $root 'invalid.exe'
        if ($env:AIRFLASH_DIAGNOSTIC_EXECUTABLE) {
            $executable = $env:AIRFLASH_DIAGNOSTIC_EXECUTABLE
        }
        $arguments = @{ Executable = $executable; OutputDirectory = $root }
        if ($env:AIRFLASH_DIAGNOSTIC_TIMEOUT_SECONDS) {
            $arguments.TimeoutSeconds = [int]$env:AIRFLASH_DIAGNOSTIC_TIMEOUT_SECONDS
        }
        if ($env:AIRFLASH_DIAGNOSTIC_TASKKILL_PATH) {
            $arguments.TaskKillPath = $env:AIRFLASH_DIAGNOSTIC_TASKKILL_PATH
        }
        & $env:AIRFLASH_DIAGNOSTIC_TEST_SCRIPT @arguments
    }
} finally {
    $json=ConvertTo-Json -InputObject @($global:diagnosticCalls.ToArray()) -Compress
    $stream=[IO.File]::Open($callsPath,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None)
    try { $bytes=[Text.Encoding]::UTF8.GetBytes($json); $stream.Write($bytes,0,$bytes.Length) }
    finally { $stream.Dispose() }
}
"""


def fixture_environment(tmp_path):
    paths = {
        "USERPROFILE": tmp_path / "synthetic-profile",
        "APPDATA": tmp_path / "synthetic-roaming",
        "LOCALAPPDATA": tmp_path / "synthetic-local",
    }
    for path in paths.values():
        path.mkdir()
    return {
        **os.environ,
        **{key: str(path) for key, path in paths.items()},
        "PROCESSOR_ARCHITECTURE": "AMD64",
        "PROCESSOR_ARCHITEW6432": "",
        "AIRFLASH_DIAGNOSTIC_TEST_SCRIPT": str(SCRIPT),
        "AIRFLASH_DIAGNOSTIC_TEST_ROOT": str(tmp_path),
    }


def _build_synthetic_executable(tmp_path, filename, source_text):
    exe = tmp_path / filename
    source = tmp_path / (exe.stem + ".cs")
    source.write_text(source_text, encoding="utf-8")
    build = subprocess.run(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", COMPILE_SYNTHETIC_EXECUTABLE],
        env={
            **os.environ,
            "AIRFLASH_SYNTHETIC_SOURCE_PATH": str(source),
            "AIRFLASH_SYNTHETIC_EXE": str(exe),
        },
        capture_output=True,
        timeout=60,
    )
    assert build.returncode == 0, build.stderr.decode(errors="replace")
    assert exe.exists()
    return exe


def _build_synthetic_diagnostic(tmp_path):
    return _build_synthetic_executable(
        tmp_path, "synthetic-diagnostic.exe", SYNTHETIC_DIAGNOSTIC_SOURCE
    )


def _build_synthetic_taskkill(tmp_path):
    return _build_synthetic_executable(
        tmp_path, "synthetic-taskkill.exe", SYNTHETIC_TASKKILL_SOURCE
    )


def _process_is_alive(pid):
    command = (
        f"if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ 'alive' }} "
        "else { 'gone' }"
    )
    run = subprocess.run(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", command],
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert run.returncode == 0, run.stderr
    return run.stdout.strip() == "alive"


def _kill_process_tree(pid):
    subprocess.run(
        ["taskkill", "/PID", str(pid), "/T", "/F"],
        capture_output=True,
        timeout=20,
    )


STOP_HELPER_PREAMBLE = r"""
$ErrorActionPreference = 'Stop'
$tokens = $null; $errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile(
    $env:AIRFLASH_DIAGNOSTIC_TEST_SCRIPT, [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw $errors[0] }
$function = $ast.Find({ param($node)
    $node -is [Management.Automation.Language.FunctionDefinitionAst] -and
    $node.Name -eq 'Stop-OwnedDiagnosticProcessTree'
}, $true)
if ($null -eq $function) { throw 'Missing Stop-OwnedDiagnosticProcessTree.' }
Invoke-Expression $function.Extent.Text
"""


def test_collector_service_mocks_are_available_without_invoking_collector(tmp_path):
    run = subprocess.run(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", COLLECTOR_HARNESS],
        env={**fixture_environment(tmp_path), "AIRFLASH_DIAGNOSTIC_MODE": "validate-mocks"},
        capture_output=True,
        timeout=20,
    )
    assert run.returncode == 0, run.stderr.decode(errors="replace")
    assert json.loads((tmp_path / "service-calls.json").read_text()) == [
        "synthetic-os", "synthetic-events"
    ]
    assert not list(tmp_path.glob("AirFlash-diagnostics-*"))


def test_launch_failure_still_produces_bounded_archive(tmp_path):
    exe = tmp_path / "invalid.exe"
    with exe.open("xb") as output:
        output.write(b"This is not an executable")
    run = subprocess.run(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", COLLECTOR_HARNESS],
        env={**fixture_environment(tmp_path), "AIRFLASH_DIAGNOSTIC_MODE": "collect"},
        capture_output=True,
        timeout=30,
    )
    assert run.returncode == 0, run.stderr.decode(errors="replace")
    assert json.loads((tmp_path / "service-calls.json").read_text()) == [
        "synthetic-os", "synthetic-events"
    ]
    archive = next(tmp_path.glob("AirFlash-diagnostics-*.zip"))
    with zipfile.ZipFile(archive) as zip_file:
        assert zip_file.namelist() == ["report.json"]
        report = json.loads(zip_file.read("report.json"))
    assert report["launch"]["win32_error"] in (193, 216)  # Bad image / machine mismatch.
    assert report["application"]["sha256"] == hashlib.sha256(exe.read_bytes()).hexdigest()
    assert report["os"] == {
        "build": "17763", "ubr": 123, "display_version": "Synthetic", "edition": "FixtureOnly",
        "os_architecture": "AMD64", "collector_architecture": "AMD64",
    }
    assert len(report["events"]) == 1
    assert report["events"][0]["provider"] == "AirFlashFixture"
    assert report["events"][0]["message"] == "AirFlash synthetic failure [user-path]"
    assert str(tmp_path).lower() not in json.dumps(report).lower()


def test_redaction_preserves_json_and_removes_sensitive_labels(tmp_path):
    # Load the actual function AST without invoking the collector or starting any process.
    harness = r"""
    $ErrorActionPreference = 'Stop'
    $directory = $env:AIRFLASH_DIAGNOSTIC_TEST_ROOT
    $tokens = $null; $errors = $null
    $ast = [Management.Automation.Language.Parser]::ParseFile(
        $env:AIRFLASH_DIAGNOSTIC_TEST_SCRIPT, [ref]$tokens, [ref]$errors)
    if ($errors.Count) { throw $errors[0] }
    $function = $ast.Find({ param($node)
        $node -is [Management.Automation.Language.FunctionDefinitionAst] -and
        $node.Name -eq 'Protect-Text'
    }, $true)
    Invoke-Expression $function.Extent.Text
    $fixture = @{ pin = 123456; private_key = 'secret-material'; password = 'p"ass';
        path = $env:USERPROFILE; clean = 'startup failed' } | ConvertTo-Json
    $protected = Protect-Text $fixture
    $protected | ConvertFrom-Json | Out-Null
    $path=Join-Path $directory 'protected.json'
    if ([IO.Path]::GetDirectoryName($path) -cne $directory) {
        throw 'Invalid fixture output boundary.'
    }
    $stream=[IO.File]::Open($path,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None)
    try { $bytes=[Text.Encoding]::UTF8.GetBytes($protected); $stream.Write($bytes,0,$bytes.Length) }
    finally { $stream.Dispose() }
    """
    run = subprocess.run(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", harness],
        env=fixture_environment(tmp_path),
        capture_output=True,
        timeout=20,
    )
    assert run.returncode == 0, run.stderr.decode(errors="replace")
    result = json.loads((tmp_path / "protected.json").read_text(encoding="utf-8-sig"))
    assert result["pin"] == result["private_key"] == result["password"] == "[redacted]"
    assert result["path"] == "[user-path]"
    assert result["clean"] == "startup failed"


def test_quick_host_preserves_exit_code_unicode_environment_and_quoted_paths(tmp_path):
    root = tmp_path / "fixture with spaces"
    root.mkdir()
    exe = _build_synthetic_diagnostic(root)
    run = subprocess.run(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", COLLECTOR_HARNESS],
        env={
            **fixture_environment(root),
            "AIRFLASH_DIAGNOSTIC_MODE": "collect",
            "AIRFLASH_DIAGNOSTIC_EXECUTABLE": str(exe),
            "AIRFLASH_SYNTHETIC_PID_FILE": "",
            "AIRFLASH_FIXTURE_VALUE": "café",
        },
        capture_output=True,
        timeout=20,
    )
    assert run.returncode == 0, run.stderr.decode(errors="replace")
    with zipfile.ZipFile(next(root.glob("AirFlash-diagnostics-*.zip"))) as archive:
        assert json.loads(archive.read("report.json"))["launch"]["exit_code"] == 17
        assert json.loads(archive.read("compatibility.json")) == {"ok": True}
        assert archive.read("host-trace.txt") == b"synthetic trace"


def test_timeout_terminates_owned_process_tree_and_writes_bounded_report(tmp_path):
    exe = _build_synthetic_diagnostic(tmp_path)
    pid_file = tmp_path / "synthetic-pids.txt"
    sentinel = subprocess.Popen(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 60"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        run = subprocess.run(
            [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", COLLECTOR_HARNESS],
            env={
                **fixture_environment(tmp_path),
                "AIRFLASH_DIAGNOSTIC_MODE": "collect",
                "AIRFLASH_DIAGNOSTIC_EXECUTABLE": str(exe),
                "AIRFLASH_DIAGNOSTIC_TIMEOUT_SECONDS": "5",
                "AIRFLASH_SYNTHETIC_PID_FILE": str(pid_file),
            },
            capture_output=True,
            timeout=25,
        )
        assert run.returncode == 0, run.stderr.decode(errors="replace")
        assert sentinel.poll() is None, "Collector terminated an unrelated process."
        assert pid_file.exists(), run.stderr.decode(errors="replace")
        pids = [int(value) for value in pid_file.read_text(encoding="utf-8").split()]
        assert len(pids) == 2
        probe = subprocess.run(
            [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", VERIFY_PROCESSES_GONE],
            env={**os.environ, "AIRFLASH_DIAGNOSTIC_PIDS": " ".join(map(str, pids))},
            capture_output=True,
            timeout=20,
        )
        assert probe.returncode == 0, probe.stderr.decode(errors="replace")
        archive = next(tmp_path.glob("AirFlash-diagnostics-*.zip"))
        with zipfile.ZipFile(archive) as zip_file:
            assert zip_file.namelist() == ["report.json"]
            report = json.loads(zip_file.read("report.json"))
        assert report["launch"]["timed_out"] is True
        assert report["launch"]["timeout_seconds"] == 5
        assert report["launch"]["terminated"] is True
        assert report["launch"]["termination"] == "tree"
        assert any("timed out" in message for message in report["diagnostics_error"])
    finally:
        if sentinel.poll() is None:
            sentinel.kill()
            sentinel.wait(timeout=10)


def test_timeout_taskkill_failure_reports_host_only_and_leaves_child(tmp_path):
    exe = _build_synthetic_diagnostic(tmp_path)
    fake_taskkill = _build_synthetic_taskkill(tmp_path)
    pid_file = tmp_path / "synthetic-pids.txt"
    sentinel = subprocess.Popen(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 60"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    child_pid = None
    try:
        # Captured pipes prove the surviving child no longer inherits them.
        run = subprocess.run(
            [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", COLLECTOR_HARNESS],
            env={
                **fixture_environment(tmp_path),
                "AIRFLASH_DIAGNOSTIC_MODE": "collect",
                "AIRFLASH_DIAGNOSTIC_EXECUTABLE": str(exe),
                "AIRFLASH_DIAGNOSTIC_TIMEOUT_SECONDS": "5",
                "AIRFLASH_SYNTHETIC_PID_FILE": str(pid_file),
                "AIRFLASH_DIAGNOSTIC_TASKKILL_PATH": str(fake_taskkill),
                "AIRFLASH_DIAGNOSTIC_TASKKILL_EXIT": "1",
            },
            capture_output=True,
            timeout=30,
        )
        stderr_text = run.stderr.decode(errors="replace")
        assert run.returncode == 0, stderr_text
        assert sentinel.poll() is None, "Collector terminated an unrelated process."
        assert pid_file.exists(), stderr_text
        pids = [int(value) for value in pid_file.read_text(encoding="utf-8").split()]
        assert len(pids) == 2
        host_pid, child_pid = pids
        assert not _process_is_alive(host_pid)
        assert _process_is_alive(child_pid)
        archive = next(tmp_path.glob("AirFlash-diagnostics-*.zip"))
        with zipfile.ZipFile(archive) as zip_file:
            assert zip_file.namelist() == ["report.json"]
            report = json.loads(zip_file.read("report.json"))
        assert report["launch"]["timed_out"] is True
        assert report["launch"]["terminated"] is False
        assert report["launch"]["termination"] == "host_only"
        assert any(
            "not confirmed terminated" in message for message in report["diagnostics_error"]
        )
    finally:
        if child_pid is not None:
            _kill_process_tree(child_pid)
        if sentinel.poll() is None:
            sentinel.kill()
            sentinel.wait(timeout=10)


def test_stop_helper_reports_failed_for_unstarted_process(tmp_path):
    harness = STOP_HELPER_PREAMBLE + r"""
$unstarted = New-Object Diagnostics.Process
Stop-OwnedDiagnosticProcessTree $unstarted
"""
    run = subprocess.run(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", harness],
        env=fixture_environment(tmp_path),
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert run.returncode == 0, run.stderr
    assert run.stdout.strip() == "Failed"


def test_stop_helper_single_deadline_bounds_slow_taskkill_and_falls_back(tmp_path):
    fake_taskkill = _build_synthetic_taskkill(tmp_path)
    harness = STOP_HELPER_PREAMBLE + r"""
$startInfo = New-Object Diagnostics.ProcessStartInfo
$startInfo.FileName = Join-Path $env:SystemRoot 'System32\ping.exe'
$startInfo.Arguments = '-n 60 127.0.0.1'
$startInfo.UseShellExecute = $false
$startInfo.CreateNoWindow = $true
$startInfo.RedirectStandardOutput = $true
$process = [Diagnostics.Process]::Start($startInfo)
try {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $taskKill = $env:AIRFLASH_DIAGNOSTIC_TASKKILL_PATH
$result = Stop-OwnedDiagnosticProcessTree -Process $process -WaitMilliseconds 2000 `
    -TaskKillPath $taskKill
    $clock.Stop()
    $exited = $process.HasExited
} finally {
    if (-not $process.HasExited) { $process.Kill() }
    $process.Dispose()
}
@{result=$result; elapsed_ms=$clock.ElapsedMilliseconds; exited=$exited} |
    ConvertTo-Json -Compress
"""
    run = subprocess.run(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", harness],
        env={
            **fixture_environment(tmp_path),
            "AIRFLASH_DIAGNOSTIC_TASKKILL_PATH": str(fake_taskkill),
            "AIRFLASH_DIAGNOSTIC_TASKKILL_DELAY_MS": "6000",
            "AIRFLASH_DIAGNOSTIC_TASKKILL_EXIT": "1",
        },
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert run.returncode == 0, run.stderr
    result = json.loads(run.stdout.strip())
    assert result["result"] == "HostOnlyTerminated"
    assert result["exited"] is True
    assert result["elapsed_ms"] < 2800


def test_stop_helper_uses_system_taskkill_not_path_shadow(tmp_path):
    fake_taskkill = _build_synthetic_taskkill(tmp_path)
    shadow = tmp_path / "taskkill.exe"
    shutil.copyfile(fake_taskkill, shadow)
    marker = tmp_path / "shadow-ran.txt"
    harness = STOP_HELPER_PREAMBLE + r"""
$startInfo = New-Object Diagnostics.ProcessStartInfo
$startInfo.FileName = Join-Path $env:SystemRoot 'System32\ping.exe'
$startInfo.Arguments = '-n 60 127.0.0.1'
$startInfo.UseShellExecute = $false
$startInfo.CreateNoWindow = $true
$startInfo.RedirectStandardOutput = $true
$process = [Diagnostics.Process]::Start($startInfo)
try {
    $result = Stop-OwnedDiagnosticProcessTree -Process $process -WaitMilliseconds 4000
    $exited = $process.HasExited
} finally {
    if (-not $process.HasExited) { $process.Kill() }
    $process.Dispose()
}
@{result=$result; exited=$exited} | ConvertTo-Json -Compress
"""
    run = subprocess.run(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", harness],
        env={
            **fixture_environment(tmp_path),
            "PATH": str(tmp_path) + os.pathsep + os.environ.get("PATH", ""),
            "AIRFLASH_DIAGNOSTIC_TASKKILL_MARKER": str(marker),
        },
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert run.returncode == 0, run.stderr
    result = json.loads(run.stdout.strip())
    assert result["result"] == "TreeTerminated"
    assert result["exited"] is True
    assert not marker.exists(), "PATH-shadowed taskkill.exe must never execute"
