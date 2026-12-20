"""Acceptance tests for the machine-readable current-run truth contract."""

from __future__ import annotations

import json
import re
import unittest
from pathlib import Path


REPO = Path(__file__).resolve().parents[2]
RUN_ID = "GLOSS_TOTAL_COMPLETION_AND_HARDENING_SUPERPASS_20260526"


class CurrentRunTruthContractTests(unittest.TestCase):
    def test_current_run_line_resolves_to_existing_run_directory(self) -> None:
        current_run = REPO / "docs/codex-runs/CURRENT_RUN.md"
        text = current_run.read_text(encoding="utf-8")
        match = re.search(r"Current run:\s*`?([^`\n]+)`?", text)
        self.assertIsNotNone(match, "machine-readable Current run contract is missing")
        assert match is not None
        run_id = match.group(1).strip()
        run_dir = (REPO / "docs/codex-runs" / run_id).resolve()
        runs_root = (REPO / "docs/codex-runs").resolve()
        self.assertTrue(run_dir.is_relative_to(runs_root))
        self.assertTrue(run_dir.is_dir(), f"Current run directory does not exist: {run_id}")

    def test_current_run_warns_historical_release_ready_is_not_current(self) -> None:
        text = (REPO / "docs/codex-runs/CURRENT_RUN.md").read_text(encoding="utf-8")
        lowered = text.lower()
        self.assertIn("historical", lowered)
        self.assertIn("not a current release claim", lowered)
        self.assertIn("release_ready: true", text)
        self.assertIn("d17a5f2", text)
        self.assertIn("RELEASE_CANDIDATE_GATE_RESULTS.json", text)
        self.assertIn("release_ready: false", text)
        self.assertIn("exact-head GitHub Actions", text)
        self.assertIn("docs/CURRENT_FEATURE_MATRIX.md", text)

    def test_archived_receipt_is_superseded_without_rewriting_history(self) -> None:
        receipt_path = (
            REPO
            / "docs/codex-runs"
            / RUN_ID
            / "FINAL_RECEIPT.json"
        )
        receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
        self.assertIs(receipt.get("release_ready"), True)
        supersession = receipt.get("supersession")
        self.assertIsInstance(supersession, dict)
        assert isinstance(supersession, dict)
        self.assertTrue(supersession.get("historical"))
        self.assertEqual(supersession.get("bound_commit"), "d17a5f2")
        self.assertEqual(
            supersession.get("superseded_by"),
            f"docs/codex-runs/{RUN_ID}/RELEASE_CANDIDATE_GATE_RESULTS.json",
        )
        self.assertIs(supersession.get("current_release_ready"), False)
        self.assertTrue(supersession.get("superseded_at"))


if __name__ == "__main__":
    unittest.main()
