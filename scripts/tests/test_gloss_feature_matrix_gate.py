"""Behavior tests for matrix consistency and package-configuration agreement."""
from __future__ import annotations

import importlib.util
from pathlib import Path
import shutil
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
MODULE = ROOT / "scripts/gloss_feature_matrix_gate.py"
SPEC = importlib.util.spec_from_file_location("gloss_feature_matrix_gate", MODULE)
assert SPEC is not None and SPEC.loader is not None
GATE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(GATE)


class FeatureMatrixConsistencyTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.repo = Path(self.temporary.name)
        (self.repo / "docs").mkdir()
        (self.repo / "src-tauri").mkdir()
        (self.repo / "validation").mkdir()
        shutil.copy2(ROOT / "src-tauri/tauri.conf.json", self.repo / "src-tauri/tauri.conf.json")
        shutil.copy2(ROOT / "validation/gloss_installer_smoke_gate.py",
                     self.repo / "validation/gloss_installer_smoke_gate.py")
        self.matrix_path = self.repo / "docs/CURRENT_FEATURE_MATRIX.md"
        self.valid_matrix = (ROOT / "docs/CURRENT_FEATURE_MATRIX.md").read_text()
        self.matrix_path.write_text(self.valid_matrix)

    def tearDown(self):
        self.temporary.cleanup()

    def test_current_matrix_passes_consistency_gate(self):
        self.assertEqual(GATE.validate(self.repo), [])

    def test_unknown_status_is_rejected(self):
        fixture = self.valid_matrix.replace("| PDF ingestion | degraded |", "| PDF ingestion | shipping |", 1)
        self.matrix_path.write_text(fixture)
        self.assertTrue(any("unknown status" in failure for failure in GATE.validate(self.repo)))

    def test_empty_runtime_truth_cell_is_rejected(self):
        fixture = self.valid_matrix.replace(
            "| PDF ingestion | degraded | Bounded local pure-Rust PDF text extraction is implemented and fixture-tested; OCR, forms, and layout fidelity remain unsupported. |",
            "| PDF ingestion | degraded | |", 1)
        self.assertNotEqual(fixture, self.valid_matrix, "fixture mutation must target a real matrix row")
        self.matrix_path.write_text(fixture)
        self.assertTrue(any("empty runtime-truth/evidence" in failure
                            for failure in GATE.validate(self.repo)))

    def test_malformed_double_pipe_row_is_rejected(self):
        """A row that opens with `||` is malformed and must not be certified.

        Regression witness: the gate previously popped the leading empty cell and
        certified the broken row, so a malformed release-facing matrix could pass.
        """
        fixture = self.valid_matrix.replace(
            "| Installer package smoke |", "|| Installer package smoke |", 1)
        self.assertNotEqual(fixture, self.valid_matrix, "fixture mutation must target a real matrix row")
        self.matrix_path.write_text(fixture)
        failures = GATE.validate(self.repo)
        self.assertTrue(any("malformed matrix row" in failure for failure in failures), failures)

    def test_row_with_a_missing_feature_cell_is_rejected(self):
        """A row missing its Feature cell must fail, not be silently dropped.

        The fixture keeps the REQUIRED feature name "DB doctor" present elsewhere
        in the matrix, so the pre-existing required-name check cannot fire. Only
        the new empty-Feature-cell branch can produce a failure. The assertion
        therefore names that branch specifically, which means this test CANNOT
        pass against the pre-fix gate.
        """
        fixture = self.valid_matrix + (
            "\n| DB doctor | partial | duplicated required feature |\n"
            "|  | partial | row whose Feature cell was blanked |\n"
        )
        self.assertIn("| DB doctor |", fixture, "the required feature name must remain present")
        self.matrix_path.write_text(fixture)
        failures = GATE.validate(self.repo)
        self.assertTrue(failures, "a row with a missing Feature cell must not pass the gate")
        self.assertTrue(
            any("empty Feature cell" in failure for failure in failures),
            f"the empty-Feature-cell branch must be the cause of the rejection: {failures}",
        )
        self.assertFalse(
            any("feature matrix missing" in failure for failure in failures),
            f"the required-name check must not be what fired: {failures}",
        )

    def test_deb_rpm_claim_conflicting_with_appimage_configuration_is_rejected(self):
        fixture = self.valid_matrix.replace(
            "`.deb` and `.rpm` are **unsupported** in the current package gate.",
            "`.deb` and `.rpm` are supported package formats.", 1)
        self.assertNotEqual(fixture, self.valid_matrix, "fixture mutation must target the installer row")
        self.matrix_path.write_text(fixture)
        failures = GATE.validate(self.repo)
        self.assertTrue(any("claims unsupported package format" in failure for failure in failures), failures)


if __name__ == "__main__":
    unittest.main()
