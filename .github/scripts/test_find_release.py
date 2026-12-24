import hashlib
import io
import json
import unittest
import zipfile
from unittest.mock import patch

import find_release as release


class ReleaseTest(unittest.TestCase):
    tag = "v0.5.0"
    sha = "a" * 40

    def setUp(self):
        self.run = {
            "id": 1,
            "event": "workflow_dispatch",
            "head_branch": "master",
            "head_sha": "b" * 40,
            "conclusion": "success",
            "html_url": "release",
        }
        self.artifact = {"id": 2, "expired": False, "name": "release-checksums"}
        self.source = {"tag": self.tag, "sha": self.sha}
        self.digest = "sha256:" + hashlib.sha256(b"sums").hexdigest()
        self.log = f"ts [command]/usr/bin/git log -1 --format=%H\nts {self.sha}\n".encode()
        self.api = patch.object(release, "api", side_effect=self.response)
        self.api.start()
        self.addCleanup(self.api.stop)
        git = patch.object(release.subprocess, "run")
        self.git = git.start()
        self.git.return_value.returncode = 0
        self.addCleanup(git.stop)

    def response(self, path):
        if path.startswith("actions/workflows/"):
            return json.dumps(
                {"workflow_runs": [self.run] if "event=" + self.run["event"] in path else []}
            )
        if path.startswith("releases/tags/"):
            return json.dumps(
                {
                    "tag_name": self.tag,
                    "draft": False,
                    "assets": [{"name": "SHA256SUMS", "digest": self.digest}],
                }
            )
        if path.startswith("actions/runs/1/artifacts"):
            return json.dumps({"artifacts": [self.artifact]})
        if path == "actions/artifacts/2/zip":
            data = io.BytesIO()
            with zipfile.ZipFile(data, "w") as archive:
                archive.writestr("SHA256SUMS", b"sums")
                if self.source:
                    archive.writestr("source.json", json.dumps(self.source))
            return data.getvalue()
        if path == "actions/runs/1/jobs":
            return json.dumps(
                {
                    "jobs": [
                        {
                            "id": 3,
                            "name": "Verify archives and publish if requested",
                            "conclusion": "success",
                            "steps": [{"name": "Publish GitHub Release", "conclusion": "success"}],
                        }
                    ]
                }
            )
        if path == "actions/jobs/3/logs":
            return self.log
        self.fail(path)

    def find(self):
        return release.find_release(self.tag, self.sha)

    def test_manual(self):
        self.assertEqual(self.find(), "release")
        self.source["sha"] = self.run["head_sha"]
        self.assertIsNone(self.find())
        self.source = {"tag": "v0.4.5", "sha": self.sha}
        self.assertIsNone(self.find())

    def test_legacy(self):
        self.source = None
        self.assertEqual(self.find(), "release")
        self.log = b"ts " + self.sha.encode()
        self.assertIsNone(self.find())

    def test_checksums(self):
        self.digest = "sha256:wrong"
        self.assertIsNone(self.find())

    def test_expired(self):
        self.artifact["expired"] = True
        self.assertIsNone(self.find())

    def test_untrusted_revision(self):
        self.git.return_value.returncode = 1
        self.assertIsNone(self.find())

    def test_failed_release(self):
        self.run["conclusion"] = "failure"
        self.assertIsNone(self.find())

    def test_tag_push(self):
        self.run.update(event="push", head_branch=self.tag, head_sha=self.sha)
        self.assertEqual(self.find(), "release")
        self.run["head_sha"] = "b" * 40
        self.assertIsNone(self.find())
