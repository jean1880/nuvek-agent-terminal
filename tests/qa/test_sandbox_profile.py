import hashlib
import json
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PROFILE = ROOT / ".config" / "sandbox-seccomp.json"
DOCKER_DEFAULT = "2ebf3bdba229d3d972cfc3721001306de96cc5113a14b29cb510c2edd91ca84a"
NEW_USER_NAMESPACE = 0x10000000


class SandboxProfile(unittest.TestCase):
    """The rights of the container that runs the merge queue's sandbox tests."""

    def test_it_is_dockers_default_and_three_rules(self):
        """The profile allows what bubblewrap needs beside Docker's own list, and nothing else."""
        profile = json.loads(PROFILE.read_text())
        added = profile["syscalls"][-3:]
        del profile["syscalls"][-3:]
        digest = hashlib.sha256(json.dumps(profile, sort_keys=True).encode()).hexdigest()
        self.assertEqual(digest, DOCKER_DEFAULT)
        self.assertEqual([rule["names"] for rule in added],
                         [["clone"], ["unshare"], ["mount", "pivot_root", "umount2"]])
        clone, unshare = (rule["args"] for rule in added[:2])
        self.assertEqual(clone, [{"index": 0, "value": NEW_USER_NAMESPACE, "valueTwo": NEW_USER_NAMESPACE,
                                  "op": "SCMP_CMP_MASKED_EQ"}])
        self.assertEqual(unshare, [{"index": 0, "value": NEW_USER_NAMESPACE, "op": "SCMP_CMP_EQ"}])

    def test_the_container_has_these_rights_only(self):
        """The Makefile gives the container no other right, and no CI job passes more."""
        makefile = (ROOT / "Makefile").read_text()
        rights = re.search(r"^SANDBOX_RIGHTS = ((?:.*\\\n)*.*)$", makefile, re.M).group(1)
        self.assertEqual(rights.replace("\\\n", " ").split(), [
            "--network", "none", "--user", "1000:1000", "--cap-drop", "ALL",
            "--security-opt", "no-new-privileges",
            "--security-opt", "seccomp=.config/sandbox-seccomp.json",
            "--security-opt", "systempaths=unconfined",
        ])
        for workflow in (ROOT / ".github" / "workflows").glob("*.yml"):
            text = workflow.read_text()
            for word in ("ENGINE_ARGS", "SANDBOX_RIGHTS", "--privileged"):
                self.assertNotIn(word, text, workflow.name)


if __name__ == "__main__":
    unittest.main()
