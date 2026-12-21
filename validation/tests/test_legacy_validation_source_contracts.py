import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


REPO = Path(__file__).resolve().parents[2]


class LegacyValidationSourceContracts(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.repo = Path(work.name)
        files = [
            "docs/codex-runs/CURRENT_RUN.md",
            "src/components/chat/ChatPanel.tsx",
            "src/components/settings/SettingsDialog/index.tsx",
            "src/lib/types.ts",
            "src/stores/chatStore.ts",
            "src-tauri/src/commands/settings.rs",
            "src-tauri/src/features.rs",
            "src-tauri/src/state.rs",
            "src-tauri/src/ingestion/embed.rs",
            "src-tauri/src/ingestion/embedding_cache.rs",
            "src-tauri/src/ingestion/embedding_contract.rs",
            "src-tauri/src/memory/semantic_memory_adapter.rs",
        ]
        files += [f"src-tauri/src/providers/{p}.rs"
                  for p in ["mod", "openai", "anthropic", "ollama", "llamacpp"]]
        for name in files:
            dest = self.repo / name
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(REPO / name, dest)

    def run_gate(self, script, repo_flag=True):
        args = ["--repo", str(self.repo)] if repo_flag else [str(self.repo)]
        result = subprocess.run(
            [sys.executable, str(REPO / script), *args],
            check=False, text=True, capture_output=True,
        )
        return result.returncode, json.loads(result.stdout)

    def mutate(self, path, before, after):
        target = self.repo / path
        source = target.read_text()
        self.assertIn(before, source)
        target.write_text(source.replace(before, after))

    def test_egress_checker_keeps_receipt_required_and_checks_each_provider(self):
        gate = "validation/gloss_security_egress_gate.py"
        code, data = self.run_gate(gate)
        self.assertEqual(code, 1)
        self.assertEqual(len(data["failures"]), 1)
        self.assertIn("missing security egress receipt", data["failures"][0])

        self.mutate("src-tauri/src/providers/openai.rs", "return Err(provider_http_failure(",
                    "return Err(wrong_helper(")
        code, data = self.run_gate(gate)
        self.assertEqual(code, 1)
        self.assertTrue(any("openai.rs does not use" in error for error in data["failures"]))

    def test_fastembed_checker_rejects_opt_out_default_and_requires_receipt(self):
        gate = "validation/gloss_fastembed_download_consent_gate.py"
        code, data = self.run_gate(gate)
        self.assertEqual(code, 1)
        self.assertEqual(len(data["failures"]), 1)
        self.assertIn("missing FastEmbed consent receipt", data["failures"][0])

        self.mutate("src-tauri/src/state.rs", 'set_setting(features::FASTEMBED_DOWNLOAD_CONSENT, "false")',
                    'set_setting(features::FASTEMBED_DOWNLOAD_CONSENT, "true")')
        code, data = self.run_gate(gate)
        self.assertEqual(code, 1)
        self.assertIn("missing runtime default migration", data["failures"])

    def test_a11y_checker_requires_evidence_cleanup_in_matched_cancellation(self):
        gate = "scripts/audit_ui_disclosure_a11y.py"
        code, data = self.run_gate(gate, repo_flag=False)
        self.assertEqual((code, data["status"]), (0, "pass"))

        name = "src/stores/chatStore.ts"
        target = self.repo / name
        prefix, marker, terminal = target.read_text().partition("  handleChatCancelled: (_notebookId,")
        self.assertTrue(marker)
        before = "Object.entries(state.pendingEvidence).filter(([id]) => id !== messageId)"
        self.assertIn(before, terminal)
        target.write_text(prefix + marker + terminal.replace(before, "Object.entries(state.pendingEvidence)", 1))
        code, data = self.run_gate(gate, repo_flag=False)
        self.assertEqual(code, 1)
        self.assertTrue(any("terminal cancellation" in error for error in data["errors"]))
