"""Check each packaged CLAP plugin with the independent validator."""

from contextlib import nullcontext
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def check_results(report: dict, plugin_id: str) -> list[str]:
    """Return failed checks and required instance checks without a passing result."""
    if "results" in report:
        statuses = {}
        failures = set()
        for row in report["results"]:
            ((kind, target),) = row["test"].items()
            name = target["test"]
            status = row["status"]["code"]
            if status in {"failed", "crashed"}:
                failures.add(name)
            if kind == "plugin-instance" and target["plugin_id"] == plugin_id:
                statuses[name] = status
        audio = "process-audio-basic-out-of-place"
    else:
        statuses = {row["name"]: row["status"]["code"] for row in report["plugin-tests"][plugin_id]}
        failures = {name for name, status in statuses.items() if status in {"failed", "crashed"}}
        failures.update(
            row["name"]
            for checks in report["plugin-library-tests"].values()
            for row in checks if row["status"]["code"] in {"failed", "crashed"}
        )
        audio = "process-audio-out-of-place-basic"
    required = ("descriptor-consistency", audio, "state-reproducibility-basic")
    return sorted(failures.union(name for name in required if statuses.get(name) != "success"))


def validate(directory: Path, features: list[str]) -> int:
    validator = shutil.which("clap-validator")
    if not validator:
        sys.exit("Install clap-validator from https://github.com/free-audio/clap-validator/releases")
    report_dir = os.environ.get("SOTF_CLAP_REPORT_DIR")
    if report_dir:
        Path(report_dir).mkdir(parents=True, exist_ok=True)
    expected = {directory / f"sotf_{name.replace('-', '_')}.clap": name for name in features}
    present = set(directory.glob("*.clap"))
    unexpected = present - expected.keys()
    for path in sorted(unexpected):
        print(f"Unexpected CLAP bundle: {path}")

    passed = 0
    for path, feature in expected.items():
        if path not in present:
            print(f"Missing CLAP bundle: {path}")
            continue
        suffix = "loudness-comp" if feature == "loudness-compensation" else feature
        plugin_id = f"org.spinorama.sotf.{suffix}"
        if report_dir:
            work_dir = tempfile.mkdtemp(prefix=f"{feature}-", dir=Path(report_dir).resolve())
            scratch = nullcontext(work_dir)
        else:
            scratch = tempfile.TemporaryDirectory(prefix=f"sotf-clap-{feature}-")
        with scratch as work_dir:
            result = subprocess.run(
                [validator, "validate", "--json", "--hide-output", "--plugin-id", plugin_id, path],
                capture_output=True, text=True,
                env=dict(os.environ, TMPDIR=work_dir, TMP=work_dir, TEMP=work_dir),
            )
        if report_dir:
            report_path = Path(report_dir) / feature
            report_path.with_suffix(".json").write_text(result.stdout)
            report_path.with_suffix(".stderr").write_text(result.stderr)
            report_path.with_suffix(".exit").write_text(f"{result.returncode}\n")
        try:
            failures = check_results(json.loads(result.stdout), plugin_id)
        except (ValueError, KeyError, TypeError, AttributeError):
            print(f"{path.name}: no validation report for {plugin_id}\n{result.stderr.strip()}")
            continue
        if result.returncode or failures:
            print(f"{path.name}: validator exited {result.returncode}, failed checks: {', '.join(failures)}")
            continue
        print(f"{path.name}: {plugin_id} passed")
        passed += 1
    print(f"CLAP validation: {passed}/{len(expected)} packaged plugins passed")
    return int(not expected or passed != len(expected) or bool(unexpected))


if __name__ == "__main__":
    sys.exit(validate(Path(sys.argv[1]), sys.argv[2:]))
