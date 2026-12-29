"""Validate the five cognitive bench receipts of ONE coverage profile.

Only CI tooling: these benchmarks retain the historical local output paths.
The caller owns a fresh directory, and Rust uses create_new for each receipt.
Coverage collection may deliberately continue after an instrumented failure;
qualification is nevertheless fail-closed until any exception is independently proven.
The five receipt targets must also have an unambiguous Cargo result.
"""
import json
import math
import re
import sys
from pathlib import Path


TARGETS = {
    "feedback_baseline.rs": (
        "feedback-baseline.json", "feedback_baseline_emits_json_and_passes_gates",
        ("scenarios", "all_gates_pass"),
    ),
    "feedback_scaling_bench.rs": (
        "feedback-scaling.json", "feedback_scaling_finds_safe_fallback_cap",
        ("scenarios", "largest_safe_n", "recommendation"),
    ),
    "reward_path_baseline.rs": (
        "reward-path-baseline.json", "reward_path_baseline_emits_json_and_passes_gate",
        ("scenarios", "all_gates_pass"),
    ),
    "synapse_lock_contention_bench.rs": (
        "synapse-lock-contention.json", "synapse_lock_contention_sweep",
        ("workloads", "headline_21_threads"),
    ),
    "synapse_reinforce_micro_bench.rs": (
        "synapse-reinforce-micro.json", "t3_micro_bench_10k_reinforces",
        ("substrate", "legacy", "n_reinforces"),
    ),
}
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
RUN = re.compile(r"^\s*Running tests/([^/\s]+\.rs) \([^\r\n]+\)\s*$")
RESULT = re.compile(r"^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in [0-9.]+s$")
# Cargo reports failed targets even if llvm-cov continues instrumentation.
# Child test output may interleave, so inspect definite failure signals globally
# rather than attaching all ordinary test results to the last Running line.
NONZERO_FAILED = re.compile(r"\b[1-9][0-9]* failed;\s*[0-9]+ ignored;")
CARGO_ERROR = re.compile(r"^error(?::|\[[A-Z0-9]+\]:)")
LIBTEST_FAILED = re.compile(r"^test .+ \.\.\. FAILED$")


def forbid_constant(value):
    raise ValueError(f"non-JSON constant: {value}")


def finite_float(value):
    parsed = float(value)
    if not math.isfinite(parsed):
        raise ValueError(f"nonfinite JSON value: {value}")
    return parsed


def unique_pairs(items):
    result = {}
    for key, value in items:
        if key in result:
            raise ValueError(f"duplicate JSON key: {key}")
        result[key] = value
    return result


def verify_receipts(directory):
    expected = {value[0] for value in TARGETS.values()}
    names = {p.name for p in directory.iterdir()}
    if names != expected:
        raise ValueError(f"receipt files: missing={sorted(expected-names)} unexpected={sorted(names-expected)}")
    for filename, _, keys in TARGETS.values():
        path = directory / filename
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"{filename}: not a regular receipt file")
        report = json.loads(path.read_text(encoding="utf-8"),
                            parse_constant=forbid_constant, parse_float=finite_float,
                            object_pairs_hook=unique_pairs)
        if not isinstance(report, dict) or report.get("plan") != "69e59065":
            raise ValueError(f"{filename}: invalid report identity")
        if not all(key in report for key in keys):
            raise ValueError(f"{filename}: missing receipt fields")
        for key in ("scenarios", "workloads", "substrate", "legacy"):
            if key in keys and (not isinstance(report[key], dict) or not report[key]):
                raise ValueError(f"{filename}: invalid {key}")
        # A non-armed benchmark may legitimately report a missed performance
        # target. Its actual libtest result is checked separately.
        if "all_gates_pass" in keys and type(report["all_gates_pass"]) is not bool:
            raise ValueError(f"{filename}: invalid gate observation")


def verify_results(log):
    runs = {target: [] for target in TARGETS}
    current = None
    failure_signals = []
    for number, raw in enumerate(log.splitlines(), start=1):
        line = ANSI.sub("", raw).strip()
        if ("test result: FAILED" in line or NONZERO_FAILED.search(line)
                or CARGO_ERROR.match(line) or LIBTEST_FAILED.fullmatch(line)):
            failure_signals.append(f"line {number}: {line}")
        match = RUN.fullmatch(line)
        if line.startswith("Running "):
            current = None
        if match and match[1] in TARGETS:
            current = match[1]
            runs[current].append({"test": [], "result": []})
            continue
        if current is None:
            continue
        record = runs[current][-1]
        name = TARGETS[current][1]
        if line.startswith(f"test {name} ..."):
            record["test"].append(line == f"test {name} ... ok")
        if line.startswith("test result:"):
            record["result"].append(bool(RESULT.fullmatch(line)))
            current = None
    failures = [target for target, results in runs.items()
                if results != [{"test": [True], "result": [True]}]]
    if failures:
        raise ValueError(f"receipt targets not proven successful: {', '.join(failures)}")
    if failure_signals:
        raise ValueError("coverage profile not qualified: unclassified test/runner failure signals "
                         f"({len(failure_signals)}): " + "; ".join(failure_signals[:8]))


def main():
    if len(sys.argv) != 3:
        raise SystemExit("usage: verifier_recus_couverture.py DIR CARGO_LOG")
    directory, log = map(Path, sys.argv[1:])
    try:
        verify_receipts(directory)
        verify_results(log.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise SystemExit(f"receipt coverage gate: {error}") from error
    print(f"five fresh receipts and five successful tests verified; no runner failure signal: {directory}")


if __name__ == "__main__":
    main()
