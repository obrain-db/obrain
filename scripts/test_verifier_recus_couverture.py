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


class ReceiptGate(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        for filename, _, keys in TARGETS.values():
            report = {"plan": "69e59065"}
            report.update({key: {"measured": 1} for key in keys})
            if "all_gates_pass" in keys:
                report["all_gates_pass"] = False  # legitimate unarmed observation
            (self.directory / filename).write_text(json.dumps(report), encoding="utf-8")

    def test_complete(self):
        verify_receipts(self.directory)
        verify_results(passing_log())

    def test_missing_and_unexpected(self):
        path = self.directory / "feedback-baseline.json"
        path.rename(self.directory / "old.json")
        with self.assertRaises(ValueError):
            verify_receipts(self.directory)

    def test_truncated_or_non_json(self):
        for bad in ['{"plan":', '{"plan":"69e59065","scenarios":{"x":NaN},"all_gates_pass":true}']:
            (self.directory / "feedback-baseline.json").write_text(bad, encoding="utf-8")
            with self.assertRaises(ValueError):
                verify_receipts(self.directory)

    def test_duplicate_keys(self):
        (self.directory / "feedback-baseline.json").write_text(
            '{"plan":"69e59065","scenarios":{"x":1},"all_gates_pass":true,"all_gates_pass":false}',
            encoding="utf-8",
        )
        with self.assertRaises(ValueError):
            verify_receipts(self.directory)

    def test_wrong_report_identity(self):
        path = self.directory / "feedback-baseline.json"
        path.write_text('{"plan":"old","scenarios":{"x":1},"all_gates_pass":true}', encoding="utf-8")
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
