"""Negative controls for the CI-only receipt gate."""
import json
import tempfile
import unittest
from pathlib import Path

from verifier_recus_couverture import TARGETS, verify_receipts, verify_results


def passing_log():
    return "\n".join(
        f"     Running tests/{target} (target/release/{target})\n"
        "running 1 test\n"
        f"test {value[1]} ... ok\n"
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.00s"
        for target, value in TARGETS.items()
    )


def source_shaped_reports():
    # Synthetic metrics, not measured data; keys and sweep sizes are copied
    # independently from the five Rust JSON producers.
    base = {"plan": "69e59065"}
    sizes = {"1k": 1000, "10k": 10000, "100k": 100000}
    percentiles = {"p50_ns": 200000, "p95_ns": 400000, "p99_ns": 600000}
    feedback = dict(base, gate_p99_ms=50.0, gate_write_amplification=5.0,
                    all_gates_pass=False, scenarios={
                        label: dict(percentiles, synapses_seeded=n, cycles=100, nodes_per_cycle=32,
                                    reinforces_per_cycle=496, p99_ms=0.6,
                                    scans_total_delta=300000, reinforces_total_delta=49600,
                                    write_amplification_ratio=6.05,
                                    gate_p99_pass=True, gate_amplification_pass=False)
                        for label, n in sizes.items()})
    scaling = dict(base, current_fallback_cap=8, gate_p99_ms=50.0, safety_factor=2.0,
                   safety_threshold_ms=25.0, seed_synapses=10000, largest_safe_n=32,
                   recommendation="FALLBACK_CAP can be safely raised from 8 to 32.",
                   scenarios={
                       str(n): dict(percentiles, n_context_nodes=n, pairs_per_cycle=n*(n-1)//2,
                                    cycles=100, p99_ms=0.6 if n <= 32 else 40.0,
                                    scans_total_delta=100, reinforces_total_delta=500,
                                    scans_per_reinforce=0.2, safe_under_gate_div_safety=n <= 32)
                       for n in (8, 16, 24, 32, 48, 64, 100, 200)})
    reward = dict(base, gate_p99_ms=50.0, all_gates_pass=True, scenarios={
        label: dict(percentiles, nodes=n, pre_seeded_with_reward=n//2, cycles=100,
                    ops_per_cycle=16, p99_ms=0.6, gate_p99_pass=True)
        for label, n in sizes.items()})
    contention = dict(base, thread_sweep=[1, 2, 4, 8, 16, 21, 32], ops_per_thread=5000,
                      workloads={
                          workload: {str(n): dict(percentiles, p999_ns=900000, threads=n,
                                                 ops_per_thread=5000, throughput_ops_per_sec=2000.0*n,
                                                 scaling_efficiency=1.0, p99_ms=0.6,
                                                 p99_amplification_vs_1thread=1.0,
                                                 dashmap_full_scans_delta=0)
                                     for n in (1, 2, 4, 8, 16, 21, 32)}
                          for workload in ("shared", "disjoint")},
                      headline_21_threads={
                          workload: dict(threads_at_crash_scenario=21, p99_amplification_21t_vs_1t=1.0,
                                         scaling_efficiency_21t=1.0, throughput_21t_ops_per_sec=42000.0,
                                         p99_ms_21t=0.6)
                          for workload in ("shared", "disjoint")})
    micro = dict(base, n_reinforces=10000, plan_aspiration_total_ms=50.0, hard_gate_total_ms=250.0,
                 substrate=dict(total_ms=300.0, p50_ns=20000, p99_ns=60000, p999_ns=90000,
                                queued_metadata_writes=10000, passes_aspiration=False, passes_hard_gate=False),
                 legacy=dict(total_ms=100.0, p50_ns=8000, p99_ns=20000),
                 decomposition=dict(ram_floor_ms=100.0, substrate_column_wal_overhead_ms=200.0,
                                    lpg_writes_in_hot_path=0),
                 feedback_sla_projection=dict(fallback_cap=32, reinforces_per_feedback_worst_case=496,
                                              projected_feedback_ms_at_measured_per_call=14.88,
                                              feedback_sla_ms=50.0))
    return dict(zip(
        ("feedback-baseline.json", "feedback-scaling.json", "reward-path-baseline.json",
         "synapse-lock-contention.json", "synapse-reinforce-micro.json"),
        (feedback, scaling, reward, contention, micro),
    ))


class ReceiptGate(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        self.reports = source_shaped_reports()
        for filename, report in self.reports.items():
            (self.directory / filename).write_text(json.dumps(report), encoding="utf-8")

    def test_complete(self):
        verify_receipts(self.directory)
        verify_results(passing_log())

    def test_no_safe_n_is_a_valid_observation(self):
        report = self.reports["feedback-scaling.json"]
        report["largest_safe_n"] = None
        report["recommendation"] = "Even N=8 exceeds the safety threshold."
        for scenario in report["scenarios"].values():
            scenario["safe_under_gate_div_safety"] = False
        (self.directory / "feedback-scaling.json").write_text(json.dumps(report), encoding="utf-8")
        verify_receipts(self.directory)

    def test_malformed_measurements(self):
        mutants = [
            ("feedback-baseline.json", ("all_gates_pass",), True),
            ("feedback-baseline.json", ("scenarios", "1k", "reinforces_per_cycle"), 0),
            ("reward-path-baseline.json", ("scenarios", "10k", "gate_p99_pass"), False),
            ("feedback-scaling.json", ("scenarios", "16", "pairs_per_cycle"), 0),
            ("synapse-reinforce-micro.json", ("substrate", "queued_metadata_writes"), 9999),
            ("synapse-lock-contention.json", ("workloads", "shared", "21", "ops_per_thread"), 0),
            ("synapse-lock-contention.json", ("headline_21_threads", "shared", "throughput_21t_ops_per_sec"), 0.0),
            ("feedback-scaling.json", ("largest_safe_n",), {}),
            ("feedback-scaling.json", ("largest_safe_n",), True),
            ("feedback-scaling.json", ("largest_safe_n",), 5),
            ("feedback-scaling.json", ("largest_safe_n",), 64),  # inconsistent otherwise legitimate N
            ("feedback-scaling.json", ("recommendation",), {}),
            ("feedback-scaling.json", ("recommendation",), " "),
            ("synapse-lock-contention.json", ("headline_21_threads",), None),
            ("synapse-lock-contention.json", ("headline_21_threads", "shared", "threads_at_crash_scenario"), 20),
            ("synapse-lock-contention.json", ("headline_21_threads", "disjoint", "throughput_21t_ops_per_sec"), None),
            ("synapse-reinforce-micro.json", ("n_reinforces",), True),
            ("synapse-reinforce-micro.json", ("n_reinforces",), 10001),
            ("synapse-reinforce-micro.json", ("substrate", "total_ms"), None),
            ("feedback-baseline.json", ("scenarios", "1k", "p99_ms"), None),
            ("reward-path-baseline.json", ("scenarios", "10k", "p99_ns"), "123"),
            ("synapse-reinforce-micro.json", ("decomposition", "ram_floor_ms"), -1.0),
        ]
        for filename, keys, value in mutants:
            with self.subTest(filename=filename, keys=keys, value=value):
                changed = json.loads(json.dumps(self.reports[filename]))
                target = changed
                for key in keys[:-1]:
                    target = target[key]
                target[keys[-1]] = value
                path = self.directory / filename
                path.write_text(json.dumps(changed), encoding="utf-8")
                with self.assertRaises(ValueError):
                    verify_receipts(self.directory)
                path.write_text(json.dumps(self.reports[filename]), encoding="utf-8")
        verify_receipts(self.directory)

    def test_missing_and_unexpected(self):
        path = self.directory / "feedback-baseline.json"
        path.rename(self.directory / "old.json")
        with self.assertRaises(ValueError):
            verify_receipts(self.directory)

    def test_truncated_or_non_json(self):
        good = json.dumps(self.reports["feedback-baseline.json"])
        for bad in ['{"plan":', good.replace('"p99_ms": 0.6', '"p99_ms": NaN', 1),
                    good.replace('"p99_ms": 0.6', '"p99_ms": 1e999', 1)]:
            (self.directory / "feedback-baseline.json").write_text(bad, encoding="utf-8")
            with self.assertRaises(ValueError):
                verify_receipts(self.directory)

    def test_duplicate_keys(self):
        (self.directory / "feedback-baseline.json").write_text(
            json.dumps(self.reports["feedback-baseline.json"])[:-1] + ', "all_gates_pass": true}',
            encoding="utf-8",
        )
        with self.assertRaises(ValueError):
            verify_receipts(self.directory)

    def test_wrong_report_identity(self):
        path = self.directory / "feedback-baseline.json"
        path.write_text(json.dumps(dict(self.reports["feedback-baseline.json"], plan="old")), encoding="utf-8")
        with self.assertRaises(ValueError):
            verify_receipts(self.directory)

    def test_failed_even_with_receipt(self):
        verify_receipts(self.directory)
        log = passing_log().replace("feedback_baseline_emits_json_and_passes_gates ... ok",
                                    "feedback_baseline_emits_json_and_passes_gates ... FAILED")
        with self.assertRaises(ValueError):
            verify_results(log)

    def test_unclassified_failure_after_all_five_successes(self):
        verify_receipts(self.directory)
        good = passing_log()
        ordinary_ok = (
            "\nRunning tests/ordinary.rs (target/release/ordinary)\n"
            "running 2 tests\n"
            "test ordinary ... ok\n"
            "test optional ... ignored, deliberately unarmed\n"
            "test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s"
        )
        verify_results(good + ordinary_ok)
        ordinary_failure = ordinary_ok.replace(
            "test ordinary ... ok", "test ordinary ... FAILED"
        ).replace("ok. 1 passed; 0 failed", "FAILED. 0 passed; 1 failed")
        mutants = [
            ordinary_failure,
            "\ntest result: ok. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s",
            "\ntest ordinary ... FAILED",  # no summary yet
            "\nerror: test failed, to rerun pass `-p obrain-engine --test ordinary`",
            "\nerror: process didn't exit successfully (signal: 9, SIGKILL)",
            "\n\x1b[31mtest result: FAILED.\x1b[0m",
            "\nerror[E0308]: mismatched types",
        ]
        for change in mutants:
            with self.subTest(change=change), self.assertRaises(ValueError):
                verify_results(good + change)

    def test_absent_duplicate_and_wrong_context(self):
        log = passing_log()
        for bad in [log + "\n" + log, log.replace("Running tests/feedback_baseline.rs",
                                                   "Running tests/wrong.rs"), log.split("\n", 4)[-1]]:
            with self.assertRaises(ValueError):
                verify_results(bad)


if __name__ == "__main__":
    unittest.main()
