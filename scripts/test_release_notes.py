"""Exercise the same Git history and tag formats as the release workflow."""

import os
import re
import shutil
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

from release_notes import generate, highlight

ROOT = Path(__file__).resolve().parents[1]


class ReleaseNotesTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.addCleanup(os.chdir, Path.cwd())
        os.chdir(temp.name)
        self.git("init", "-q")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.org")
        self.git("config", "core.hooksPath", "/dev/null")
        self.commit("feat: old feature")
        self.git("tag", "v0.9.0")

    def git(self, *args):
        subprocess.run(["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", *args],
                       check=True)

    def commit(self, message, path="app.txt"):
        file = Path(path)
        file.parent.mkdir(exist_ok=True, parents=True)
        file.write_text(message)
        self.git("add", path)
        self.git("commit", "-qm", message)

    def notes(self, annotation=None):
        args = ["-a", "-m", annotation] if annotation else []
        self.git("tag", *args, "v0.9.1")
        return generate("v0.9.1", "runpockets/pockets")

    def test_v091_lightweight_tag_never_leaks_runner_subject_or_hashes(self):
        self.commit("fix(ui): restore keyboard navigation in the Hub")
        self.commit("security(hub): check Compose overrides")
        self.commit("ci: use the Mac mini runner")
        body = self.notes()
        self.assertEqual([s for s in body.splitlines() if s.startswith("- ")],
                         ["- Restore keyboard navigation in the Hub", "- Check Compose overrides"])
        self.assertNotIn("runner", body)
        self.assertNotIn("old feature", body)
        self.assertIn("brew upgrade", body)
        self.assertIn("packaging/install.sh", body)
        self.assertIn("compare/v0.9.0...v0.9.1", body)

    def test_maintenance_only_release_has_safe_fallback(self):
        self.commit("fix: change runner", ".github/workflows/ci.yml")
        self.commit("fix(ci): internal fix")
        self.commit("docs: internal guide")
        self.commit("untyped message")
        self.commit("chore: clean up")
        body = self.notes("Release v0.9.1")
        self.assertEqual([s for s in body.splitlines() if s.startswith("- ")],
                         ["- Improvements and fixes."])
        self.assertNotIn("Release v0.9.1", body)

    def test_trailers_override_or_hide_eligible_changes(self):
        self.commit("feat(hub): implementation details\n\nRelease-note: Find Pockets faster.")
        self.commit("fix: invisible fix\n\nRelease-note: none")
        body = self.notes("Release v0.9.1")
        self.assertIn("- Find Pockets faster.", body)
        self.assertNotIn("implementation details", body)
        self.assertNotIn("invisible fix", body)

    def test_ui_polish_stays_in_the_changelog(self):
        self.commit("style(ui): adjust memory bar colors")
        self.commit("fix(ui): align Hub cards\n\nRelease-note: none")
        self.commit("feat(ui): add branch picker and adjust spacing\n\n"
                    "Release-note: Choose which branch to follow for updates.")
        body = self.notes()
        self.assertEqual([s for s in body.splitlines() if s.startswith("- ")],
                         ["- Choose which branch to follow for updates."])
        self.assertIn("compare/v0.9.0...v0.9.1", body)

    def test_hand_written_notes_replace_generated_bullets(self):
        self.commit("feat: generated item")
        body = self.notes("Pockets v0.9.1\n\n- A clearer Hub.")
        self.assertIn("- A clearer Hub.", body)
        self.assertNotIn("Generated item", body)

    def test_release_job_keeps_hand_written_notes(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        step = re.search(r"- name: Generate release notes\n(?: +#.*\n)* +run: \|\n((?: {10}.*\n)+)",
                         workflow)
        self.assertIsNotNone(step)
        Path("scripts").mkdir()
        shutil.copy(ROOT / "scripts/release_notes.py", "scripts")
        self.git("add", "scripts")
        self.commit("feat: generated item")
        self.git("tag", "-a", "-m", "Release v0.9.1\n\n- A clearer Hub.", "v0.9.1")
        self.git("clone", "-q", ".", "job")
        os.chdir("job")
        # actions/checkout points the tag straight at the commit.
        self.git("tag", "-f", "v0.9.1", "v0.9.1^{commit}")
        subprocess.run(["bash", "-e", "-c", textwrap.dedent(step[1])], check=True,
                       env={**os.environ, "GITHUB_REF_NAME": "v0.9.1",
                            "GITHUB_REPOSITORY": "runpockets/pockets"})
        body = Path("RELEASE_NOTES.md").read_text()
        self.assertIn("- A clearer Hub.", body)
        self.assertNotIn("Generated item", body)

    def test_conventional_annotation_does_not_replace_highlights(self):
        self.commit("perf: load faster [skip ci]")
        body = self.notes("ci: runner configuration")
        self.assertIn("- Load faster", body)
        self.assertNotIn("runner", body)
        self.assertNotIn("[skip ci]", body)

    def test_only_eligible_subjects_are_automatic_highlights(self):
        for kind in ("ci", "build", "refactor", "test", "chore", "docs", "style", "unknown"):
            self.assertIsNone(highlight(kind + ": internal", ""))
        self.assertEqual(highlight("sec(core)!: protect backups", ""), ("Security", "Protect backups"))
        self.assertEqual(highlight("fix(build): show progress", ""), ("Fixes", "Show progress"))


if __name__ == "__main__":
    unittest.main()
