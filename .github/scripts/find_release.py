"""Find Release CI evidence for a tagged checkout, including manual releases."""

import hashlib
import io
import json
import os
import re
import subprocess
import zipfile


def api(path):
    command = ["gh", "api", f"repos/{os.environ['GITHUB_REPOSITORY']}/{path}"]
    # Runner logs contain ANSI color codes. Capture them only for parsing.
    if path.endswith("/logs") and os.environ.get("GITHUB_ACTIONS"):
        command.append("--allow-escape-sequences")
    return subprocess.check_output(command)


def legacy_checkout(run_id, sha):
    # Older Release artifacts lack source metadata. The publishing job checked
    # out needs.validate.outputs.sha for release notes, just like CI and build.
    jobs = json.loads(api(f"actions/runs/{run_id}/jobs"))["jobs"]
    for job in jobs:
        if (
            job["name"] != "Verify archives and publish if requested"
            or job["conclusion"] != "success"
        ):
            continue
        if not any(
            step["name"] == "Publish GitHub Release" and step["conclusion"] == "success"
            for step in job["steps"]
        ):
            continue
        log = api(f"actions/jobs/{job['id']}/logs").decode()
        commits = re.findall(
            r"^\S+ \[command\]/usr/bin/git log -1 --format=%H\r?\n\S+ ([a-f0-9]{40})\r?$",
            log,
            re.MULTILINE,
        )
        return commits == [sha]
    return False


def matches(run, tag, sha, digest):
    artifacts = json.loads(api(f"actions/runs/{run['id']}/artifacts?name=release-checksums"))[
        "artifacts"
    ]
    for artifact in artifacts:
        if artifact["expired"] or artifact["name"] != "release-checksums":
            continue
        data = api(f"actions/artifacts/{artifact['id']}/zip")
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            if "sha256:" + hashlib.sha256(archive.read("SHA256SUMS")).hexdigest() != digest:
                continue
            if "source.json" in archive.namelist():
                return json.loads(archive.read("source.json")) == {"tag": tag, "sha": sha}
            return legacy_checkout(run["id"], sha)
    return False


def find_release(tag, sha):
    workflow = "actions/workflows/release.yml/runs?status=success"
    pushed = json.loads(api(f"{workflow}&event=push&head_sha={sha}"))
    for run in pushed["workflow_runs"]:
        if (
            run["head_branch"] == tag
            and run["head_sha"] == sha
            and run["event"] == "push"
            and run["conclusion"] == "success"
        ):
            return run["html_url"]

    release = json.loads(api(f"releases/tags/{tag}"))
    if release["draft"] or release["tag_name"] != tag:
        return None
    digest = next((a["digest"] for a in release["assets"] if a["name"] == "SHA256SUMS"), None)
    if not digest:
        return None

    # A dispatch records the workflow revision, not the tested checkout.
    manual = json.loads(api(f"{workflow}&event=workflow_dispatch&branch=master&per_page=10"))
    for run in manual["workflow_runs"]:
        if (
            run["event"] != "workflow_dispatch"
            or run["head_branch"] != "master"
            or run["conclusion"] != "success"
        ):
            continue
        if subprocess.run(
            ["git", "merge-base", "--is-ancestor", run["head_sha"], "origin/master"], check=False
        ).returncode:
            continue
        if matches(run, tag, sha, digest):
            return run["html_url"]
    return None


if __name__ == "__main__":
    url = find_release(os.environ["TAG"], os.environ["SHA"])
    if url:
        print(url)
