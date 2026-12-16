"""Keep docs/installer.md in step with scripts/install.sh."""

import re
import subprocess
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
DOC = ROOT / "docs/installer.md"
INSTALLER = ROOT / "scripts/install.sh"


class InstallerDocTest(unittest.TestCase):
    def setUp(self):
        self.doc = DOC.read_text(encoding="utf-8")
        self.installer = INSTALLER.read_text(encoding="utf-8")

    def test_platform_table_matches_installer_selection(self):
        selected = {}
        for alternatives, target in re.findall(
            r"^\s+([\w/|]+)\) target=([\w-]+)\s*;;", self.installer, re.M
        ):
            for pair in alternatives.split("|"):
                selected[tuple(pair.split("/"))] = target
        self.assertTrue(selected)

        names = {"macOS": "Darwin", "Linux": "Linux"}
        documented = {}
        for host, target in re.findall(r"^\| (\w+ `[^|]+) \| `([\w-]+)` \|$", self.doc, re.M):
            os_name = names[host.split()[0]]
            for arch in re.findall(r"`([^`]+)`", host):
                documented[(os_name, arch)] = target
        self.assertEqual(documented, selected)

    def test_required_commands_are_documented(self):
        commands = re.search(r"for tool in ([^;]+); do", self.installer)
        self.assertIsNotNone(commands)
        for command in commands.group(1).split() + ["sha256sum", "shasum"]:
            with self.subTest(command=command):
                self.assertIn(f"`{command}`", self.doc)

    def test_documented_failure_messages_exist_in_installer(self):
        table = self.doc.split("## Failures\n", 1)[1].split("\n## ", 1)[0]
        messages = re.findall(r"^\| `([^`]+)` \|", table, re.M)
        self.assertGreaterEqual(len(messages), 10)
        for message in messages:
            # The fixed text before the first placeholder is what the script prints.
            fixed = message.split("<", 1)[0].rstrip()
            with self.subTest(message=message):
                self.assertIn(fixed, self.installer)

    def test_documented_options_match_help(self):
        result = subprocess.run(
            ["bash", str(INSTALLER), "--help"], text=True, capture_output=True, check=True
        )
        self.assertEqual(result.stderr, "")
        options = re.findall(r"^\| `(--[\w-]+) \w+` \|", self.doc, re.M)
        self.assertEqual(options, ["--version", "--bin-dir"])
        for option in options:
            self.assertIn(option, result.stdout)
        self.assertIn("bash scripts/install.sh --help", self.doc)

    def test_page_is_indexed_and_local_links_resolve(self):
        self.assertIn("(installer.md)", (ROOT / "docs/README.md").read_text(encoding="utf-8"))
        self.assertIn("(./docs/installer.md)", (ROOT / "README.md").read_text(encoding="utf-8"))
        links = re.findall(r"\]\(([^)]+)\)", self.doc)
        local = [link.split("#", 1)[0] for link in links if not link.startswith("https://")]
        self.assertTrue(local)
        for link in filter(None, local):
            with self.subTest(link=link):
                self.assertTrue((DOC.parent / link).exists())


if __name__ == "__main__":
    unittest.main()
