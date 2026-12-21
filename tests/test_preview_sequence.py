"""Exercise preview labels with no publish, process launch or installer side effects."""

import os
import shutil
import subprocess
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
PWSH = shutil.which("pwsh")
pytestmark = pytest.mark.skipif(PWSH is None, reason="PowerShell 7 required")


def test_preview_versions_are_canonical_and_opt_in():
    script = r"""
    $ErrorActionPreference = 'Stop'
    . ./scripts/package-version.ps1
    if ((Get-AirFlashReleaseArtifactVersion 0.7.4) -cne '0.7.4') {throw 'stable'}
    if ((Get-AirFlashReleaseArtifactVersion 0.7.4 preview) -cne '0.7.4-rc.1') {throw 'default'}
    foreach ($number in '1','2','10') {
        $value = Get-AirFlashReleaseArtifactVersion 0.7.4 preview -PreviewNumber $number
        if ($value -cne "0.7.4-rc.$number") {throw "label $number"}
    }
    foreach ($number in '','0','01','-1','+2','2.1','２',"2`n",'2+sha',' 2') {
        try { $null = Get-AirFlashReleaseArtifactVersion 0.7.4 preview -PreviewNumber $number }
        catch { continue }
        throw "accepted $number"
    }
    try { $null = Get-AirFlashReleaseArtifactVersion 0.7.4 stable -PreviewNumber 2 }
    catch { exit 0 }
    throw 'accepted a preview sequence for stable'
    """
    result = subprocess.run(
        [PWSH, "-NoProfile", "-NonInteractive", "-Command", script],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.parametrize(
    "channel,number,expected",
    [
        ("stable", "1", "0.7.4"),
        ("preview", "2", "0.7.4-rc.2"),
        ("preview", "01", None),
        ("stable", "2", None),
    ],
)
def test_workflow_uses_one_preview_version(tmp_path, channel, number, expected):
    path = ROOT / ".github/workflows/fork-integration-validation.yml"
    job = next(iter(yaml.safe_load(path.read_text(encoding="utf-8"))["jobs"].values()))
    steps = {step.get("name"): step for step in job["steps"]}
    script = (
        "$ErrorActionPreference = 'Stop'\nfunction git { $env:SOURCE_COMMIT }\n"
        + steps["Validate preview inputs before checkout"]["run"]
        + steps["Verify requested source"]["run"]
    )
    output = tmp_path / "github-env"
    env = dict(
        os.environ,
        PREVIEW_NUMBER=number,
        PACKAGE_CHANNEL=channel,
        VALIDATION_VERSION="0.7.4",
        SOURCE_COMMIT="1" * 40,
        GITHUB_ENV=str(output),
    )
    result = subprocess.run(
        [PWSH, "-NoProfile", "-NonInteractive", "-Command", script],
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if expected is None:
        assert result.returncode != 0 and not output.exists()
        return
    assert result.returncode == 0, result.stdout + result.stderr
    assert output.read_text(encoding="utf-8").strip() == f"ARTIFACT_VERSION={expected}"
    provenance = steps["Record exact source and package provenance"]["run"]
    assert "$artifactVersion = $env:ARTIFACT_VERSION" in provenance
    assert "Get-AirFlashReleaseArtifactVersion" not in provenance
    assert steps["Preserve verified portable preview"]["with"]["path"].splitlines() == [
        "dist/AirFlash.exe",
        "dist/SHA256SUMS.txt",
        "dist/validation-manifest.json",
    ]
