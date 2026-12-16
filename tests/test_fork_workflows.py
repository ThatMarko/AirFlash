"""Execute workflow report guards with synthetic data, never the application."""

import base64
import json
import os
import re
import shutil
import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
SOURCE = Path(os.environ.get("AIRFLASH_WORKFLOW_SOURCE_ROOT", ROOT))
PWSH = shutil.which("pwsh")
requires_pwsh = pytest.mark.skipif(PWSH is None, reason="PowerShell 7 is required")


def _workflow(name):
    return (SOURCE / ".github" / "workflows" / name).read_text(encoding="utf-8")


def _guard(name, message):
    # The legacy optional routes had no report guard: exit zero alone passed.
    return next(
        (line.strip() for line in _workflow(name).splitlines() if message in line),
        "",
    )


def _layout_guard(name):
    lines = _workflow(name).splitlines()
    start = next(i for i, line in enumerate(lines) if "if (@($layout.normal).Count" in line)
    end = next(
        i
        for i in range(start, len(lines))
        if "AllGlyphsInsideValue" in lines[i] and "throw" in lines[i]
    )
    return "\n".join(lines[start : end + 2])


def _evaluate(fragment, case, tmp_path):
    environment = os.environ.copy()
    environment["AIRFLASH_WORKFLOW_CASE"] = json.dumps(case)
    script = (
        r"""
$ErrorActionPreference = 'Stop'
$case = $env:AIRFLASH_WORKFLOW_CASE | ConvertFrom-Json
$result = $case.report; $observed = $case.report; $layout = $case.layout
$exitCode = $case.exit_code; $culture = 'en-US'; $language = 'zh-TW'
$Clipboard = $true; $problems = [Collections.Generic.List[string]]::new()
$program = Join-Path $env:AIRFLASH_WORKFLOW_FIXTURE 'Program.cs'
try {
"""
        + fragment
        + r"""
    if ($problems.Count) { throw ($problems -join '; ') }
    @{accepted=$true} | ConvertTo-Json -Compress
} catch { @{accepted=$false;error=$_.Exception.Message} | ConvertTo-Json -Compress }
"""
    )
    environment["AIRFLASH_WORKFLOW_FIXTURE"] = str(tmp_path)
    encoded = base64.b64encode(script.encode("utf-16-le")).decode("ascii")
    result = subprocess.run(
        [PWSH, "-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
        env=environment,
        capture_output=True,
        text=True,
        timeout=15,
        check=True,
    )
    return json.loads(result.stdout)


def _report(mode):
    return {
        "ok": True,
        "mode": mode,
        "culture": "en-US",
        "ui_culture": "zh-TW",
        "checks": ["synthetic assertion"],
    }


REPORT_GUARDS = [
    (
        "fork-ui-diagnostics-validation.yml",
        "Synthetic apphost DPI check failed:",
        "--ui-diagnostics-smoke",
        "zh-CN",
    ),
    ("fork-integration-validation.yml", "Portable UI failed:", "full", "en-US"),
    (
        "fork-integration-validation.yml",
        "Portable DPI check failed:",
        "--ui-diagnostics-smoke",
        "zh-CN",
    ),
]


@requires_pwsh
@pytest.mark.parametrize("workflow,message,mode,culture", REPORT_GUARDS)
@pytest.mark.parametrize(
    "change",
    ["healthy", "wrong-mode", "empty-checks", "missing-checks", "not-array", "wrong-culture"],
)
def test_requested_report_route_and_assertions(workflow, message, mode, culture, change, tmp_path):
    report = _report(mode)
    report["culture"] = culture
    if change == "wrong-mode":
        report["mode"] = "--ui-password-smoke"
    elif change == "empty-checks":
        report["checks"] = []
    elif change == "missing-checks":
        report.pop("checks")
    elif change == "not-array":
        report["checks"] = "synthetic assertion"
    elif change == "wrong-culture":
        report["culture"] = "fr-FR"
    actual = _evaluate(_guard(workflow, message), {"report": report, "exit_code": 0}, tmp_path)
    assert actual["accepted"] == (change == "healthy"), actual


@requires_pwsh
@pytest.mark.parametrize(
    "workflow",
    ["fork-ui-diagnostics-validation.yml", "fork-integration-validation.yml"],
)
@pytest.mark.parametrize("change", ["healthy", "duplicate-counter", "missing-counter", "bad-dpi"])
def test_both_distinct_counters_are_measured(workflow, change, tmp_path):
    first = {
        "Name": "MonitorPaddedFramesValue",
        "DpiX": 1.25,
        "DpiY": 1.25,
        "Fits": True,
        "Visible": True,
        "AllGlyphsInsideValue": True,
        "RenderedCharacters": 20,
    }
    second = dict(first, Name="MonitorFullyPaddedPacketsValue")
    cards = [first, second]
    if change == "duplicate-counter":
        cards = [first, first]
    elif change == "missing-counter":
        cards = [first]
    elif change == "bad-dpi":
        second["DpiY"] = 1.0
    actual = _evaluate(
        _layout_guard(workflow), {"layout": {"normal": cards, "minimum": cards}}, tmp_path
    )
    assert actual["accepted"] == (change == "healthy"), actual


@requires_pwsh
@pytest.mark.parametrize(
    "change", ["healthy", "broad-route", "empty-checks", "not-array", "no-paste", "failed"]
)
def test_optional_clipboard_requires_actual_paste_proof(change, tmp_path):
    report = _report("--ui-pairing-smoke")
    report["ui_culture"] = "en-US"
    marker = "real PIN paste applies the single-line and sixteen-character editing bounds"
    report["checks"].append(marker)
    if change == "broad-route":
        report["mode"] = "full"
    elif change == "empty-checks":
        report["checks"] = []
    elif change == "not-array":
        report["checks"] = marker
    elif change == "no-paste":
        report["checks"] = ["pairing without clipboard"]
    elif change == "failed":
        report["ok"] = False
    actual = _evaluate(
        _guard("group-native-validation.yml", "PIN clipboard report did not prove"),
        {"report": report},
        tmp_path,
    )
    assert actual["accepted"] == (change == "healthy"), actual


@requires_pwsh
@pytest.mark.parametrize(
    "change", ["healthy", "missing", "not-synthetic", "incomplete", "unsettled", "native-owner"]
)
def test_optional_dns_requires_complete_synthetic_helper_proof(change, tmp_path):
    report = {
        "ok": True,
        "synthetic": True,
        "completedHelpers": 6,
        "parentAdapterSettled": True,
        "parentNativeOwners": 0,
        "startupAndReplyMilliseconds": [1, 2, 3],
        "watchdogMilliseconds": 5000,
    }
    if change == "missing":
        report = {}
    elif change == "not-synthetic":
        report["synthetic"] = False
    elif change == "incomplete":
        report["completedHelpers"] = 5
    elif change == "unsettled":
        report["parentAdapterSettled"] = False
    elif change == "native-owner":
        report["parentNativeOwners"] = 1
    actual = _evaluate(
        _guard("group-native-validation.yml", "DNS helper report did not prove"),
        {"report": report},
        tmp_path,
    )
    assert actual["accepted"] == (change == "healthy"), actual


@requires_pwsh
@pytest.mark.parametrize("change", ["healthy", "missing-program", "unsupported-source"])
def test_unsupported_historical_source_cannot_launch_normal_app(change, tmp_path):
    if change != "missing-program":
        text = (
            'if (args[0] == "--dns-resolve-helper-check") return Check.Run(args);'
            if change == "healthy"
            else "static void Main() { StartRealServices(); }"
        )
        (tmp_path / "Program.cs").write_text(text, encoding="utf-8")
    actual = _evaluate(
        _guard("group-native-validation.yml", "Historical source lacks the isolated DNS"),
        {},
        tmp_path,
    )
    assert actual["accepted"] == (change == "healthy"), actual


def _first_run(name):
    lines = _workflow(name).splitlines()
    start = next(i for i, line in enumerate(lines) if line.strip() == "run: |")
    indent = len(lines[start]) - len(lines[start].lstrip())
    end = start + 1
    while end < len(lines):
        if lines[end].strip() and len(lines[end]) - len(lines[end].lstrip()) <= indent:
            break
        end += 1
    return "\n".join(line[indent + 2 :] for line in lines[start + 1 : end])


@requires_pwsh
@pytest.mark.parametrize("workflow", ["desktop-validation.yml", "headless-validation.yml"])
def test_accepted_uppercase_sha_is_normalized_for_later_evidence(workflow, tmp_path):
    environment = os.environ.copy()
    environment.update(
        REQUESTED_SOURCE="A" * 40,
        GITHUB_REPOSITORY="ThatMarko/AirFlash",
        GITHUB_OUTPUT=str(tmp_path / "outputs"),
        GITHUB_ENV=str(tmp_path / "environment"),
        RUNNER_TEMP=str(tmp_path),
        GITHUB_WORKSPACE=str(tmp_path),
    )
    script = _first_run(workflow)
    encoded = base64.b64encode(script.encode("utf-16-le")).decode("ascii")
    subprocess.run(
        [PWSH, "-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
        env=environment,
        capture_output=True,
        text=True,
        timeout=15,
        check=True,
    )
    assert f"sha={'a' * 40}" in (tmp_path / "outputs").read_text(encoding="utf-8-sig")
    assert f"REQUESTED_SOURCE={'a' * 40}" in (tmp_path / "environment").read_text(
        encoding="utf-8-sig"
    )


@requires_pwsh
@pytest.mark.parametrize("has_paste", [True, False])
def test_desktop_clipboard_cell_requires_paste_proof(has_paste, tmp_path):
    report = _report("--ui-pairing-smoke")
    if has_paste:
        report["checks"].append(
            "real PIN paste applies the single-line and sixteen-character editing bounds"
        )
    actual = _evaluate(
        _guard("desktop-validation.yml", "Clipboard route omitted actual PIN paste assertions."),
        {"report": report},
        tmp_path,
    )
    assert actual["accepted"] == has_paste, actual


_PINNED_REMOTE_ACTION = re.compile(
    r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)*@[0-9a-f]{40}"
)
_BLOCK_SCALAR_HEADER = re.compile(
    r"^\s*(?:-\s+)*(?:[^\s:#][^:#]*:\s*)?[|>][0-9+-]*$"
)


def _quote_starts_scalar(line, index):
    before = index - 1
    while before >= 0 and line[before] in " \t":
        before -= 1
    return before < 0 or line[before] in ":{,[-"


def _strip_yaml_comment(line):
    quote = None
    index = 0
    while index < len(line):
        char = line[index]
        if quote == '"':
            if char == "\\":
                index += 2
                continue
            if char == '"':
                quote = None
        elif quote == "'":
            if char == "'":
                if index + 1 < len(line) and line[index + 1] == "'":
                    index += 2
                    continue
                quote = None
        elif char in "\"'" and _quote_starts_scalar(line, index):
            quote = char
        elif char == "#" and (index == 0 or line[index - 1] in " \t"):
            return line[:index]
        index += 1
    return line


def _yaml_scan_lines(text):
    cleaned = []
    block_indent = None
    for line in text.splitlines():
        stripped = line.strip()
        indent = len(line) - len(line.lstrip(" "))
        if block_indent is not None:
            if stripped and indent <= block_indent:
                block_indent = None
            else:
                cleaned.append("")
                continue
        without_comment = _strip_yaml_comment(line)
        if (
            stripped
            and not stripped.startswith("#")
            and _BLOCK_SCALAR_HEADER.fullmatch(without_comment.rstrip())
        ):
            block_indent = indent
            cleaned.append("")
            continue
        cleaned.append(without_comment)
    return cleaned


def _is_key_position(line, index):
    before = index - 1
    while before >= 0 and line[before] in " \t":
        before -= 1
    if before < 0 or line[before] in "{,":
        return True
    if line[before] == "-":
        start = before - 1
        while start >= 0 and line[start] in " \t":
            start -= 1
        return start < 0
    return False


def _read_quoted_scalar(line, start):
    quote = line[start]
    index = start + 1
    chars = []
    while index < len(line):
        char = line[index]
        if quote == '"' and char == "\\" and index + 1 < len(line):
            chars.append(line[index + 1])
            index += 2
            continue
        if char == quote:
            if quote == "'" and index + 1 < len(line) and line[index + 1] == "'":
                chars.append("'")
                index += 2
                continue
            return "".join(chars), index + 1
        chars.append(char)
        index += 1
    return "".join(chars), index


def _uses_refs_in_yaml(text):
    refs = []
    for line in _yaml_scan_lines(text):
        if not line:
            continue
        index = 0
        quote = None
        while index < len(line):
            char = line[index]
            if quote == '"':
                if char == "\\" and index + 1 < len(line):
                    index += 2
                    continue
                if char == '"':
                    quote = None
                index += 1
                continue
            if quote == "'":
                if char == "'":
                    if index + 1 < len(line) and line[index + 1] == "'":
                        index += 2
                        continue
                    quote = None
                index += 1
                continue
            if char in "\"'" and _quote_starts_scalar(line, index):
                quote = char
                index += 1
                continue
            if line.startswith("uses", index) and _is_key_position(line, index):
                match = re.match(r"uses[ \t]*:", line[index:])
                if match:
                    value_index = index + match.end()
                    while value_index < len(line) and line[value_index] in " \t":
                        value_index += 1
                    if value_index < len(line) and line[value_index] in "\"'":
                        ref, index = _read_quoted_scalar(line, value_index)
                    else:
                        end = value_index
                        while end < len(line) and line[end] not in ",}]":
                            end += 1
                        ref = line[value_index:end].strip()
                        index = end
                    refs.append(ref)
                    continue
            index += 1
    return refs


def _action_files(root):
    workflows_dir = root / ".github" / "workflows"
    actions_dir = root / ".github" / "actions"
    workflows = sorted(
        path
        for pattern in ("*.yml", "*.yaml")
        for path in workflows_dir.glob(pattern)
        if path.is_file()
    )
    actions = sorted(
        path
        for pattern in ("**/action.yml", "**/action.yaml")
        for path in actions_dir.glob(pattern)
        if path.is_file()
    )
    return workflows, actions


def _ref_is_pinned(ref):
    return ref.startswith("./") or bool(_PINNED_REMOTE_ACTION.fullmatch(ref))


def _unpinned_action_refs(root):
    workflows, actions = _action_files(root)
    violations = []
    for path in [*workflows, *actions]:
        for ref in _uses_refs_in_yaml(path.read_text(encoding="utf-8")):
            if not _ref_is_pinned(ref):
                violations.append(f"{path.relative_to(root).as_posix()}: {ref}")
    return violations


def _indent(line):
    return len(line) - len(line.lstrip())


def _block_entries(lines, start, indent):
    entries = {}
    end = start + 1
    while end < len(lines):
        line = lines[end]
        if line.strip() and _indent(line) <= indent:
            break
        stripped = line.strip()
        if stripped and not stripped.startswith("#") and ":" in stripped:
            key, value = stripped.split(":", 1)
            entries[key.strip()] = value.split(" #", 1)[0].strip()
        end += 1
    return entries


def _job_env(name, job):
    lines = _workflow(name).splitlines()
    job_index = next(i for i, line in enumerate(lines) if line.rstrip() == f"  {job}:")
    steps_index = next(
        i for i in range(job_index + 1, len(lines)) if lines[i].rstrip() == "    steps:"
    )
    for index in range(job_index + 1, steps_index):
        if lines[index].strip() == "env:":
            return _block_entries(lines, index, _indent(lines[index]))
    return {}


def _step_env_for_run(name, command):
    lines = _workflow(name).splitlines()
    run_index = next(i for i, line in enumerate(lines) if line.strip() == f"run: {command}")
    run_indent = _indent(lines[run_index])
    step_start = run_index
    while step_start > 0:
        step_start -= 1
        candidate = lines[step_start]
        if candidate.lstrip().startswith("- ") and _indent(candidate) < run_indent:
            break
    step_indent = _indent(lines[step_start])
    step_end = run_index + 1
    while step_end < len(lines):
        line = lines[step_end]
        if line.strip() and _indent(line) <= step_indent:
            break
        step_end += 1
    for index in range(step_start, step_end):
        if lines[index].strip() == "env:":
            return _block_entries(lines, index, _indent(lines[index]))
    return {}


def test_every_remote_workflow_action_is_pinned_to_a_full_commit():
    workflows, _ = _action_files(SOURCE)
    assert workflows
    for workflow in workflows:
        refs = _uses_refs_in_yaml(workflow.read_text(encoding="utf-8"))
        assert refs, f"{workflow.name} has no uses: references"
    violations = _unpinned_action_refs(SOURCE)
    assert not violations, "Remote actions must pin full lowercase SHAs:\n" + "\n".join(violations)


PINNED_ACTION = "actions/checkout@" + "a" * 40


@pytest.mark.parametrize(
    ("name", "text", "expected"),
    [
        ("block-pinned", f"steps:\n  - uses: {PINNED_ACTION} # v4\n", [PINNED_ACTION]),
        ("block-unpinned", "steps:\n  - uses: actions/checkout@v4\n", ["actions/checkout@v4"]),
        ("quoted-double-pinned", f'steps:\n  - uses: "{PINNED_ACTION}"\n', [PINNED_ACTION]),
        (
            "quoted-single-unpinned",
            "steps:\n  - uses: 'actions/checkout@v4'\n",
            ["actions/checkout@v4"],
        ),
        ("flow-unpinned", "steps:\n  - { uses: actions/checkout@v4 }\n", ["actions/checkout@v4"]),
        (
            "flow-named-pinned",
            f"steps:\n  - {{ name: x, uses: {PINNED_ACTION} }}\n",
            [PINNED_ACTION],
        ),
        (
            "flow-quoted-pinned",
            f"steps:\n  - {{ name: x, uses: '{PINNED_ACTION}' }}\n",
            [PINNED_ACTION],
        ),
        ("local", "steps:\n  - uses: ./local-action\n", ["./local-action"]),
        ("comment-only", "# - uses: actions/checkout@v4\n", []),
        (
            "inline-comment",
            f"steps:\n  - uses: {PINNED_ACTION} # uses: actions/other@v4\n",
            [PINNED_ACTION],
        ),
        ("block-scalar", "steps:\n  - run: |\n      echo uses: actions/checkout@v4\n", []),
        ("folded-scalar", "steps:\n  - run: >-\n      echo uses: actions/checkout@v4\n", []),
        ("inline-run", "steps:\n  - run: echo uses: actions/checkout@v4\n", []),
        ("quoted-text", 'name: "uses: actions/checkout@v4"\n', []),
    ],
)
def test_uses_scanner_handles_block_flow_quoted_and_ignored_forms(name, text, expected):
    assert _uses_refs_in_yaml(text) == expected, name


@pytest.mark.parametrize(
    ("ref", "pinned"),
    [
        (PINNED_ACTION, True),
        ("actions/checkout@v4", False),
        ("actions/checkout@" + "A" * 40, False),
        ("./local-action", True),
        ("docker://alpine:3.20", False),
        (PINNED_ACTION + " ", False),
    ],
)
def test_remote_uses_pin_policy(ref, pinned):
    assert _ref_is_pinned(ref) is pinned


@pytest.mark.parametrize(
    ("relative", "content", "expected"),
    [
        (
            ".github/workflows/validate.yaml",
            f"jobs:\n  check:\n    steps:\n      - {{ uses: {PINNED_ACTION} }}\n",
            [],
        ),
        (
            ".github/workflows/validate.yaml",
            "jobs:\n  check:\n    steps:\n      - { uses: actions/checkout@v4 }\n",
            [".github/workflows/validate.yaml: actions/checkout@v4"],
        ),
        (
            ".github/workflows/validate.yml",
            f'jobs:\n  check:\n    steps:\n      - uses: "{PINNED_ACTION}"\n',
            [],
        ),
        (
            ".github/actions/build/action.yaml",
            "runs:\n  using: composite\n  steps:\n    - { uses: actions/cache@v4 }\n",
            [".github/actions/build/action.yaml: actions/cache@v4"],
        ),
        (
            ".github/actions/build/action.yml",
            "runs:\n  using: composite\n  steps:\n    - uses: 'actions/cache@v4'\n",
            [".github/actions/build/action.yml: actions/cache@v4"],
        ),
        (
            ".github/actions/build/action.yml",
            f"runs:\n  using: composite\n  steps:\n    - uses: '{PINNED_ACTION}'\n",
            [],
        ),
    ],
)
def test_pin_guard_covers_yaml_workflows_and_composite_actions(
    tmp_path, relative, content, expected
):
    path = tmp_path / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    assert _unpinned_action_refs(tmp_path) == expected


def test_fork_integration_passes_package_channel_to_installer_lifecycle():
    step_env = _step_env_for_run(
        "fork-integration-validation.yml", "./scripts/test-installer.ps1"
    )
    job_env = _job_env("fork-integration-validation.yml", "verify")
    assert job_env.get("PACKAGE_CHANNEL") == "${{ inputs.package_channel || 'stable' }}"
    assert step_env.get("RELEASE_CHANNEL") == job_env["PACKAGE_CHANNEL"]
