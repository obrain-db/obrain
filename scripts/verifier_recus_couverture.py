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


# Match the five Rust producers, without reinterpreting their performance gates.
SWEEP = (8, 16, 24, 32, 48, 64, 100, 200)
THREADS = (1, 2, 4, 8, 16, 21, 32)
SIZES = {"1k": 1000, "10k": 10000, "100k": 100000}
WORKLOADS = ("shared", "disjoint")
PERCENTILES = "p50_ns p95_ns p99_ns"


def fields(report, where, integers="", numbers="", booleans=""):
    if not isinstance(report, dict):
        raise ValueError(f"{where}: expected object")
    for key in integers.split():
        value = report.get(key)
        if type(value) is not int or value < 0:
            raise ValueError(f"{where}.{key}: expected nonnegative integer")
    for key in numbers.split():
        value = report.get(key)
        # serde_json maps nonfinite floating-point values to null. Reject null
        # and bool explicitly, not just malformed JSON NaN/Infinity tokens.
        if not (type(value) is int and value >= 0 or
                type(value) is float and math.isfinite(value) and value >= 0):
            raise ValueError(f"{where}.{key}: expected finite nonnegative number")
    for key in booleans.split():
        if type(report.get(key)) is not bool:
            raise ValueError(f"{where}.{key}: expected boolean")


def exact_count(report, key, expected, where):
    value = report.get(key)
    if type(value) is not int or value != expected:
        raise ValueError(f"{where}.{key}: expected {expected}")


def exact_map(value, keys, where):
    if not isinstance(value, dict) or set(value) != set(keys):
        raise ValueError(f"{where}: incomplete or unexpected scenario/workload keys")
    return value


def verify_measurements(filename, report):
    if filename in ("feedback-baseline.json", "reward-path-baseline.json"):
        scenarios = exact_map(report["scenarios"], SIZES, filename)
        for label, n in SIZES.items():
            where = f"{filename}.{label}"
            entry = scenarios[label]
            if filename == "feedback-baseline.json":
                fields(entry, where,
                       PERCENTILES + " synapses_seeded cycles nodes_per_cycle reinforces_per_cycle"
                       " scans_total_delta reinforces_total_delta",
                       "p99_ms write_amplification_ratio",
                       "gate_p99_pass gate_amplification_pass")
                exact_count(entry, "synapses_seeded", n, where)
                nodes = entry["nodes_per_cycle"]
                exact_count(entry, "reinforces_per_cycle", nodes * (nodes - 1) // 2, where)
            else:
                fields(entry, where, PERCENTILES + " nodes pre_seeded_with_reward cycles ops_per_cycle",
                       "p99_ms", "gate_p99_pass")
                exact_count(entry, "nodes", n, where)
        fields(report, filename, numbers="gate_p99_ms", booleans="all_gates_pass")
        if filename == "feedback-baseline.json":
            fields(report, filename, numbers="gate_write_amplification")
        # Check the Rust producer's own verdicts, including valid non-armed misses.
        expected = all(entry["gate_p99_pass"] and
                       (filename != "feedback-baseline.json" or entry["gate_amplification_pass"])
                       for entry in scenarios.values())
        if report["all_gates_pass"] != expected:
            raise ValueError(f"{filename}.all_gates_pass: inconsistent with scenario verdicts")
    elif filename == "feedback-scaling.json":
        scenarios = exact_map(report["scenarios"], map(str, SWEEP), filename)
        for n in SWEEP:
            where = f"{filename}.{n}"
            entry = scenarios[str(n)]
            fields(entry, where,
                   PERCENTILES + " n_context_nodes pairs_per_cycle cycles scans_total_delta reinforces_total_delta",
                   "p99_ms scans_per_reinforce", "safe_under_gate_div_safety")
            exact_count(entry, "n_context_nodes", n, where)
            exact_count(entry, "pairs_per_cycle", n * (n - 1) // 2, where)
        largest = report["largest_safe_n"]
        if largest is not None and (type(largest) is not int or largest not in SWEEP):
            raise ValueError(f"{filename}.largest_safe_n: expected null or a sweep member")
        expected = max((n for n in SWEEP if scenarios[str(n)]["safe_under_gate_div_safety"]),
                       default=None)
        if largest != expected:
            raise ValueError(f"{filename}.largest_safe_n: inconsistent with measured sweep")
        if not isinstance(report["recommendation"], str) or not report["recommendation"].strip():
            raise ValueError(f"{filename}.recommendation: expected nonempty string")
        fields(report, filename, "current_fallback_cap seed_synapses",
               "gate_p99_ms safety_factor safety_threshold_ms")
    elif filename == "synapse-lock-contention.json":
        fields(report, filename, "ops_per_thread")
        workloads = exact_map(report["workloads"], WORKLOADS, filename)
        headlines = exact_map(report["headline_21_threads"], WORKLOADS, filename + ".headline")
        for workload in WORKLOADS:
            entries = exact_map(workloads[workload], map(str, THREADS), filename + "." + workload)
            for n in THREADS:
                where = f"{filename}.{workload}.{n}"
                entry = entries[str(n)]
                fields(entry, where, PERCENTILES + " p999_ns threads ops_per_thread dashmap_full_scans_delta",
                       "throughput_ops_per_sec scaling_efficiency p99_ms p99_amplification_vs_1thread")
                exact_count(entry, "threads", n, where)
                exact_count(entry, "ops_per_thread", report["ops_per_thread"], where)
            where = f"{filename}.headline.{workload}"
            fields(headlines[workload], where, "threads_at_crash_scenario",
                   "p99_amplification_21t_vs_1t scaling_efficiency_21t throughput_21t_ops_per_sec p99_ms_21t")
            exact_count(headlines[workload], "threads_at_crash_scenario", 21, where)
            for headline, key in (
                ("p99_amplification_21t_vs_1t", "p99_amplification_vs_1thread"),
                ("scaling_efficiency_21t", "scaling_efficiency"),
                ("throughput_21t_ops_per_sec", "throughput_ops_per_sec"),
                ("p99_ms_21t", "p99_ms"),
            ):
                if headlines[workload][headline] != entries["21"][key]:
                    raise ValueError(f"{where}.{headline}: inconsistent with 21-thread measurement")
        if (type(report.get("thread_sweep")) is not list
                or any(type(n) is not int for n in report["thread_sweep"])
                or report["thread_sweep"] != list(THREADS)):
            raise ValueError(f"{filename}.thread_sweep: inconsistent sweep")
    elif filename == "synapse-reinforce-micro.json":
        exact_count(report, "n_reinforces", 10000, filename)
        fields(report, filename, numbers="plan_aspiration_total_ms hard_gate_total_ms")
        fields(report["substrate"], filename + ".substrate",
               "p50_ns p99_ns p999_ns queued_metadata_writes",
               "total_ms", "passes_aspiration passes_hard_gate")
        exact_count(report["substrate"], "queued_metadata_writes",
                    report["n_reinforces"], filename + ".substrate")
        fields(report["legacy"], filename + ".legacy", "p50_ns p99_ns", "total_ms")
        fields(report.get("decomposition"), filename + ".decomposition",
               "lpg_writes_in_hot_path", "ram_floor_ms substrate_column_wal_overhead_ms")
        fields(report.get("feedback_sla_projection"), filename + ".feedback_sla_projection",
               "fallback_cap reinforces_per_feedback_worst_case",
               "projected_feedback_ms_at_measured_per_call feedback_sla_ms")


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
        # A non-armed benchmark may report a missed performance target.
        # Its actual libtest result remains checked separately.
        verify_measurements(filename, report)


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
