import unittest
from unittest.mock import patch

from release_version import release_tag


class VersionTests(unittest.TestCase):
    def test_workspace_tag_and_manual_input(self):
        tag = release_tag()
        self.assertEqual(release_tag(tag), tag)
        self.assertEqual(release_tag(tag[1:]), tag)

    def test_rejects_drift_and_unsafe_input(self):
        tag = release_tag()
        for request in ("", tag + "1", tag + "-rc1", tag + "\nother=value", "v" + tag):
            with self.subTest(request=request), self.assertRaises(ValueError):
                release_tag(request)

    def test_rejects_crate_drift(self):
        import json
        import subprocess

        metadata = json.loads(subprocess.check_output([
            "cargo", "metadata", "--format-version", "1", "--no-deps", "--locked"
        ]))
        metadata["packages"][0]["version"] += "1"
        with patch("subprocess.check_output", return_value=json.dumps(metadata)):
            with self.assertRaisesRegex(ValueError, "inherit workspace"):
                release_tag()


if __name__ == "__main__":
    unittest.main()
