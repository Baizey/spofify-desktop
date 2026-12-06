"""Plan, package and publish the canonical Desktop release in separate Actions jobs."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import time
from urllib.parse import quote

from release_version import BUMPS, assert_ancestor, git, plan_release, sha, stamp_version, version_tuple

REPO = "Baizey/spofify-desktop"
BUILD_ID = 425388343
BUILD_NAME = "Desktop release"
BUILD_PATH = ".github/workflows/release.yml"
PACKAGE_JOB = "Package desktop release"
BINARY = "spofify-desktop-linux-x86_64"
ARTIFACT = f"{BINARY}-attempt-1"
MANIFEST = "release-manifest.json"
MAX_BINARY = 64 * 1024 * 1024  # Match the updater's download limit.
MAX_INSTALLER = MAX_BINARY + 1024 * 1024
ROOT = Path.cwd()


def api(path="", *args, paged=False):
    paging = ("--paginate", "--slurp") if paged else ()
    result = subprocess.check_output(
        ["gh", "api", "--hostname", "github.com", *paging, f"repos/{REPO}{path}", *args], text=True
    )
    return json.loads(result) if result else None


def paged(path, field=None):
    return [item for page in api(path, paged=True) for item in (page[field] if field else page)]


def canonical_public_repo():
    repo = api()
    if repo["full_name"] != REPO or repo["visibility"] != "public":
        raise ValueError("Release requires the public canonical repository")


def main_sha():
    ref = api("/git/ref/heads/main")
    if ref["ref"] != "refs/heads/main" or ref["object"]["type"] != "commit":
        raise ValueError("Cannot authenticate canonical main")
    return sha(ref["object"]["sha"])


def resolve_tag(tag):
    ref = api(f"/git/ref/tags/{tag}")
    if ref["ref"] != f"refs/tags/{tag}":
        raise ValueError(f"Cannot authenticate baseline tag {tag}")
    obj = ref["object"]
    for _ in range(10):
        if obj["type"] == "commit":
            return sha(obj["sha"])
        if obj["type"] != "tag":
            break
        resolved = api(f"/git/tags/{sha(obj['sha'])}")
        if resolved["sha"] != obj["sha"]:
            break
        obj = resolved["object"]
    raise ValueError(f"Cannot resolve {tag} to a commit")


def exact_merged_pr(candidate):
    for delay in (0, 2, 4, 8):
        time.sleep(delay)
        pulls = [pr for pr in paged(f"/commits/{candidate}/pulls?per_page=100")
                 if pr["merge_commit_sha"] == candidate and pr["merged_at"] and pr["state"] == "closed"
                 and pr["base"]["ref"] == "main" and pr["base"]["repo"]["full_name"] == REPO]
        if len(pulls) == 1:
            return pulls[0]
        if pulls:
            raise ValueError("Candidate has ambiguous merged PR association")
    return None


def current_plan(candidate, *, own_draft_id=None):
    releases = paged("/releases?per_page=100")
    if own_draft_id is not None:
        releases = [release for release in releases
                    if not (release["id"] == own_draft_id and release["draft"] is True)]
    return plan_release(ROOT, candidate, releases, resolve_tag)


def output(**values):
    with open(os.environ["GITHUB_OUTPUT"], "a") as file:
        for key, value in values.items():
            file.write(f"{key}={value}\n")


def plan():
    canonical_public_repo()
    candidate = sha(git(ROOT, "rev-parse", "HEAD").strip())
    if main_sha() != candidate:
        print("Main advanced during checkout; nothing to package.")
        return
    if not exact_merged_pr(candidate):
        print("Current main is not the exact merge commit of a merged main PR; nothing to package.")
        return
    if main_sha() != candidate:
        print("Main advanced before planning; nothing to package.")
        return
    planned = current_plan(candidate)
    if not planned:
        print("Current main already has a stable release; nothing to package.")
        return
    output(sha=candidate, version=planned["version"], plan=json.dumps(planned, separators=(",", ":")))


def positive_id(value):
    if type(value) is not int or value <= 0:
        raise ValueError("Expected a positive GitHub ID")
    return value


def trusted_build(run):
    if not (run["workflow_id"] == BUILD_ID and run["name"] == BUILD_NAME and run["path"] == BUILD_PATH
            and run["repository"]["full_name"] == REPO and run["head_repository"]["full_name"] == REPO
            and run["head_branch"] == "main" and run["event"] in ("push", "workflow_dispatch")
            and run["run_attempt"] == 1 and run["status"] == "completed" and run["conclusion"] == "success"):
        raise ValueError("Upstream run is not an original successful canonical Desktop release build")
    return positive_id(run["id"]), sha(run["head_sha"])


def upstream():
    with open(os.environ["GITHUB_EVENT_PATH"]) as file:
        event = json.load(file)
    if event["action"] != "completed" or event["repository"]["full_name"] != REPO:
        raise ValueError("Unexpected publisher event")
    trigger = event["workflow_run"]
    run_id, head = trusted_build(trigger)
    run = api(f"/actions/runs/{run_id}/attempts/1")
    if trusted_build(run) != (run_id, head) or run["event"] != trigger["event"]:
        raise ValueError("Upstream run metadata does not match the triggering event")
    return run_id, head


def preflight():
    run_id, head = upstream()
    jobs = paged(f"/actions/runs/{run_id}/attempts/1/jobs?per_page=100", "jobs")
    package, = [job for job in jobs if job["name"] == PACKAGE_JOB]
    if package["status"] != "completed":
        raise ValueError("Upstream package job is not completed")
    if package["conclusion"] == "skipped":
        print("No package was planned by the upstream run.")
        return
    if package["conclusion"] != "success":
        raise ValueError("Upstream package job was not successful")
    artifacts = paged(f"/actions/runs/{run_id}/artifacts?name={ARTIFACT}&per_page=100", "artifacts")
    artifact, = artifacts
    if artifact["name"] != ARTIFACT or artifact["expired"]:
        raise ValueError("Missing usable artifact from the exact upstream run")
    output(run_id=run_id, head=head, package="true")


def names(version):
    version_tuple(version)
    return (BINARY, f"spofify-desktop-{version}-linux-x86_64.tar.gz")


def asset_digests(directory, version):
    digests = {}
    for name, limit in zip(names(version), (MAX_BINARY, MAX_INSTALLER)):
        path = directory / name
        if path.is_symlink() or not path.is_file() or not 0 < path.stat().st_size <= limit:
            raise ValueError(f"Missing or incorrectly sized release asset: {name}")
        with path.open("rb") as file:
            if name == BINARY:
                header = file.read(20)
                if not (header.startswith(b"\x7fELF\x02\x01\x01") and header[18:20] == b"\x3e\x00"):
                    raise ValueError("Release binary is not a Linux x86-64 ELF")
                file.seek(0)
            digests[name] = hashlib.file_digest(file, "sha256").hexdigest()
    return digests


def read_manifest(directory, run_id):
    path = directory / MANIFEST
    if directory.is_symlink() or path.is_symlink() or not path.is_file() or path.stat().st_size > 4096:
        raise ValueError("Missing or invalid package manifest")

    def without_duplicates(pairs):
        result = dict(pairs)
        if len(pairs) != len(result):
            raise ValueError("Duplicate manifest key")
        return result

    manifest = json.loads(path.read_text(), object_pairs_hook=without_duplicates)
    if set(manifest) != {"run_id", "plan", "digests"} or positive_id(manifest["run_id"]) != run_id:
        raise ValueError("Manifest does not belong to the triggering run")
    planned = manifest["plan"]
    if set(planned) != {"sha", "version", "bump", "baseline"} or planned["bump"] not in BUMPS:
        raise ValueError("Invalid manifest plan")
    sha(planned["sha"])
    version = planned["version"]
    assets = set(names(version))
    base = planned["baseline"]
    if base is not None:
        if set(base) != {"tag", "sha"} or not base["tag"].startswith("v"):
            raise ValueError("Invalid manifest baseline")
        version_tuple(base["tag"][1:])
        sha(base["sha"])
    if {entry.name for entry in directory.iterdir()} != assets | {MANIFEST}:
        raise ValueError("Unexpected files in package artifact")
    digests = manifest["digests"]
    if set(digests) != assets or any(not re.fullmatch("[0-9a-f]{64}", d) for d in digests.values()):
        raise ValueError("Invalid manifest asset digests")
    if digests != asset_digests(directory, version):
        raise ValueError("Package assets do not match the manifest")
    return planned, digests


def stage(directory):
    planned = json.loads(os.environ["PLAN"])
    if git(ROOT, "rev-parse", "HEAD").strip() != sha(planned["sha"]):
        raise ValueError("Package checkout does not match its release plan")
    manifest = {"run_id": positive_id(int(os.environ["GITHUB_RUN_ID"])), "plan": planned,
                "digests": asset_digests(directory, planned["version"])}
    (directory / MANIFEST).write_text(json.dumps(manifest) + "\n")


def require_current(candidate, planned, replan):
    if main_sha() != candidate:
        return False
    if replan and current_plan(candidate) != planned:
        print("The stable release baseline changed; nothing to publish.")
        return False
    return True


def upload_asset(release_path, path):
    url = f"https://uploads.github.com/repos/{REPO}{release_path}/assets?name={quote(path.name)}"
    subprocess.run(["gh", "api", "--hostname", "github.com", "--method", "POST", url,
                    "--header", "Content-Type: application/octet-stream", "--input", str(path),
                    "--silent"], check=True)


def publish(directory):
    run_id, head = upstream()
    canonical_public_repo()
    publisher = sha(os.environ["GITHUB_SHA"])
    if git(ROOT, "rev-parse", "HEAD").strip() != publisher:
        raise ValueError("Publisher is not running from its canonical main snapshot")
    assert_ancestor(ROOT, head, publisher)
    planned, digests = read_manifest(directory, run_id)
    candidate, version = planned["sha"], planned["version"]
    assert_ancestor(ROOT, head, candidate)
    if not require_current(candidate, planned, replan=True):
        print("Package was superseded; nothing to publish.")
        return
    if not exact_merged_pr(candidate):
        raise ValueError("Packaged commit is not the exact merge commit of a main PR")
    tag = f"v{version}"
    if any(ref["ref"] == f"refs/tags/{tag}" for ref in api(f"/git/matching-refs/tags/{tag}")):
        raise ValueError(f"Tag {tag} already exists; do not reuse it")
    if main_sha() != candidate:
        print("Main advanced before staging; nothing to publish.")
        return

    draft = api("/releases", "--method", "POST", "-f", f"tag_name={tag}", "-f", f"target_commitish={candidate}",
                "-f", f"name=Spofify Desktop {version}", "-F", "draft=true", "-F", "generate_release_notes=true")
    release_id = positive_id(draft["id"])
    release_path = f"/releases/{release_id}"

    def check_draft(record):
        if (record["id"], record["tag_name"], record["target_commitish"], record["draft"], record["prerelease"]) != (
            release_id, tag, candidate, True, False
        ):
            raise ValueError(f"Unexpected draft identity; inspect release {release_id}")

    check_draft(draft)
    for name in digests:
        upload_asset(release_path, directory / name)
    def check_staged():
        staged = api(release_path)
        check_draft(staged)
        if len(staged["assets"]) != len(digests) or {
            a["name"]: a["digest"] for a in staged["assets"] if a["state"] == "uploaded"
        } != {name: f"sha256:{digest}" for name, digest in digests.items()}:
            raise ValueError("GitHub draft assets do not match the verified package digests")

    check_staged()
    if current_plan(candidate, own_draft_id=release_id) != planned or main_sha() != candidate:
        # No public tag exists yet; remove only the very draft we just created and verified.
        check_staged()
        api(release_path, "--method", "DELETE")
        print("Main or the stable release baseline changed; discarded the never-public draft.")
        return
    ref = api("/git/refs", "--method", "POST", "-f", f"ref=refs/tags/{tag}", "-f", f"sha={candidate}")
    if ref["ref"] != f"refs/tags/{tag}" or ref["object"]["type"] != "commit" or ref["object"]["sha"] != candidate:
        raise ValueError("Created tag does not match the packaged commit")
    # The create-only tag is the irreversible admission point. Finish this transaction even
    # if main advances now; newer plans are locked out until the stable release is visible.
    check_staged()
    released = api(release_path, "--method", "PATCH", "-F", "draft=false", "-f", "make_latest=true")
    if released["draft"] or released["tag_name"] != tag or not released["published_at"]:
        raise ValueError(f"Unexpected response after publication; inspect release {release_id} before retrying")
    print(released["html_url"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for command in ("plan", "preflight"):
        commands.add_parser(command)
    commands.add_parser("stamp").add_argument("version")
    for command in ("stage", "publish"):
        commands.add_parser(command).add_argument("directory", type=Path)
    args = parser.parse_args()
    try:
        if args.command == "stamp":
            stamp_version(ROOT, args.version)
        elif args.command in ("stage", "publish"):
            {"stage": stage, "publish": publish}[args.command](args.directory)
        else:
            {"plan": plan, "preflight": preflight}[args.command]()
    except (KeyError, OSError, TypeError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Desktop release: {error}\n")


if __name__ == "__main__":
    main()
