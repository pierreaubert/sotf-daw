"""Render macOS CLAP bundles using caller-supplied official CLAP headers."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile


def main(directory: Path, features: list[str]) -> int:
    if sys.platform != "darwin":
        sys.exit("The native CLAP catalog probe requires macOS .clap bundles")
    include = os.environ.get("CLAP_INCLUDE_DIR")
    if not include or not (Path(include) / "clap/clap.h").is_file():
        sys.exit("Set CLAP_INCLUDE_DIR to an include directory containing clap/clap.h")
    if not features:
        sys.exit("No CLAP features were supplied")
    expected = {f"sotf_{feature.replace('-', '_')}.clap" for feature in features}
    present = {path.name for path in directory.glob("*.clap")}
    if expected != present:
        print(f"Missing bundles: {sorted(expected - present)}")
        print(f"Unexpected bundles: {sorted(present - expected)}")
        return 1
    report_dir = os.environ.get("SOTF_CLAP_NATIVE_REPORT_DIR")
    if report_dir:
        Path(report_dir).mkdir(parents=True, exist_ok=True)
    source = Path(__file__).parent / "tests/clap_catalog_probe.c"
    failed = 0
    with tempfile.TemporaryDirectory(prefix="sotf-clap-native-") as tmp:
        host = Path(tmp) / "clap-catalog-probe"
        subprocess.run(
            [os.environ.get("CC", "clang"), "-std=c11", "-Wall", "-Wextra", "-Werror",
             "-I", include, str(source), "-o", str(host)],
            check=True,
        )
        for feature in features:
            stem = f"sotf_{feature.replace('-', '_')}"
            bundle = directory / f"{stem}.clap"
            binary = bundle / "Contents/MacOS" / stem
            if not binary.is_file():
                print(f"Missing macOS CLAP executable: {binary}", file=sys.stderr)
                failed += 1
                continue
            suffix = "loudness-comp" if feature == "loudness-compensation" else feature
            modes = ["catalog"]
            if feature == "linear-phase-eq":
                modes += ["offline", "switch"]
            if feature == "gain":
                modes += ["unaffected-switch"]
            for mode in modes:
                try:
                    result = subprocess.run(
                        [str(host), str(bundle), str(binary), mode, f"org.spinorama.sotf.{suffix}"],
                        capture_output=True, text=True, timeout=30,
                    )
                    output = result.stdout + result.stderr
                    ok = result.returncode == 0
                except subprocess.TimeoutExpired as error:
                    output = f"Timed out: {error}\n"
                    ok = False
                if report_dir:
                    (Path(report_dir) / f"{feature}-{mode}.log").write_text(output)
                print(f"{bundle.name} ({mode}): {'passed' if ok else 'FAILED'}", flush=True)
                if not ok:
                    print(output, file=sys.stderr)
                    failed += 1
    print(f"Native CLAP probe: {len(features)} bundles, {failed} failed checks")
    return int(failed != 0)


if __name__ == "__main__":
    sys.exit(main(Path(sys.argv[1]), sys.argv[2:]))
