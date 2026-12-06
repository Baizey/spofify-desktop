import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import call, patch

import desktop_release as workflow
from release_version import git, plan_release, project_version, stamp_version, version_tuple


def release(tag, *, draft=False, prerelease=False, day=1):
    return dict(tag_name=tag, draft=draft, prerelease=prerelease, published_at=f"2026-01-{day:02d}T00:00:00Z")


class ReleaseVersion(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        git(self.root, "init", "-qb", "main")
        git(self.root, "config", "user.name", "Test")
        git(self.root, "config", "user.email", "test@example.invalid")
        self.base = self.commit("published\n\nRelease-Bump: major")
        git(self.root, "tag", "v3.0.0")

    def commit(self, msg):
        git(self.root, "commit", "-qm", msg, "--allow-empty")
        return git(self.root, "rev-parse", "HEAD").strip()

    def resolve(self, tag):
        return git(self.root, "rev-parse", "--verify", f"{tag}^{{commit}}").strip()

    def plan(self, candidate, releases=None):
        return plan_release(self.root, candidate, [release("v3.0.0")] if releases is None else releases, self.resolve)

    def test_strongest_of_four_commits_including_merge_and_new_release_baseline(self):
        self.commit("minor one\n\nRelease-Bump: minor")
        git(self.root, "checkout", "-qb", "feature")
        self.commit("minor two\n\nRelease-Bump: minor")
        self.commit("breaking\n\nrElEaSe-BuMp: major")
        git(self.root, "checkout", "-q", "main")
        git(self.root, "merge", "--no-ff", "-qm", "Merge PR", "feature")
        tip = self.commit("fix\n\nRelease-Bump: patch")
        self.assertEqual(self.plan(tip), {"sha": tip, "version": "4.0.0", "bump": "major",
                                          "baseline": {"tag": "v3.0.0", "sha": self.base}})
        git(self.root, "tag", "-am", "published", "v4.0.0")
        stable = [release("v4.0.0", day=2), release("v3.0.0")]
        self.assertIsNone(self.plan(tip, stable))
        next_plan = self.plan(self.commit("default patch"), stable)
        self.assertEqual((next_plan["version"], next_plan["bump"]), ("4.0.1", "patch"))

    def test_noop_on_published_sha(self):
        self.assertIsNone(self.plan(self.base))
        tip = self.commit("already published\n\nRelease-Bump: major")
        git(self.root, "tag", "-am", "published", "v3.0.1")
        self.assertIsNone(self.plan(tip, [release("v3.0.1"), release("v3.0.0", day=2)]))

    def test_absent_and_nonancestor_tags_fail_closed(self):
        tip = self.commit("main patch")
        with self.assertRaises(subprocess.CalledProcessError):
            self.plan(tip, [release("v4.0.0")])
        git(self.root, "checkout", "-qb", "diverged", self.base)
        self.commit("unrelated branch")
        git(self.root, "tag", "v4.0.0")
        with self.assertRaisesRegex(ValueError, "not a resolvable ancestor"):
            self.plan(tip, [release("v4.0.0")])

    def test_drafts_prereleases_bare_tags_and_nonstable_releases_do_not_set_baseline(self):
        tip = self.commit("small fix")
        git(self.root, "tag", "v8.0.0")
        releases = [release("v4.0.0", draft=True, day=8), release("v5.0.0", prerelease=True, day=9),
                    release("v6.0.0-beta.1", day=10), release("v3.0.0")]
        self.assertEqual(self.plan(tip, releases)["version"], "3.0.1")
        with self.assertRaisesRegex(ValueError, "already exists"):
            self.plan(tip, releases + [release("v3.0.1", draft=True)])

    def test_release_channel_refuses_to_reuse_or_decrease_stable_versions(self):
        tip = self.commit("patch")
        with self.assertRaisesRegex(ValueError, "exceed every"):
            self.plan(tip, [release("v4.0.0"), release("v3.0.0", day=2)])

    def test_empty_published_history_starts_from_zero(self):
        git(self.root, "checkout", "--orphan", "new")
        tip = self.commit("initial\n\nRelease-Bump: minor")
        self.assertEqual(self.plan(tip, [release("v3.0.0", draft=True)]), {
            "sha": tip, "version": "0.1.0", "bump": "minor", "baseline": None})

    def test_only_git_trailers_count_and_all_explicit_values_must_be_valid(self):
        tip = self.commit("fix\n\nRelease-Bump: major\nis a prose example, not a trailer\n\nSigned-off-by: Example")
        self.assertEqual(self.plan(tip)["version"], "3.0.1")
        self.commit("major\n\nRelease-Bump: major")
        for value in ("", "MAJOR", "skip", "minor patch"):
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, "Invalid Release-Bump"):
                self.plan(self.commit(f"bad marker\n\nrelease-bump: {value}"))

    def test_invalid_versions(self):
        for value in ["1.01.0", "1.2.3-rc.1", "1.2", "1.2.3.4", "4294967296.0.0"]:
            with self.subTest(value=value), self.assertRaises(ValueError):
                version_tuple(value)

    def test_stamp_only_root_version_and_keep_lock_and_project_in_agreement(self):
        manifest = self.root / "Cargo.toml"
        original_manifest = '[package]\nname = "spofify-desktop"\nversion = "0.2.0"\n\n[dependencies]\niced = "0.2.0"\n'
        manifest.write_text(original_manifest)
        lock = self.root / "Cargo.lock"
        original_lock = ('version = 4\n\n[[package]]\nname = "spofify-desktop"\nversion = "0.2.0"\n\n'
                         '[[package]]\nname = "iced"\nversion = "0.2.0"\nsource = "something"\n')
        lock.write_text(original_lock.replace("0.2.0", "0.1.0", 1))
        with self.assertRaisesRegex(ValueError, "must agree"):
            stamp_version(self.root, "1.0.0")
        lock.write_text(original_lock)
        stamp_version(self.root, "1.0.0")
        self.assertEqual(project_version(self.root), "1.0.0")
        self.assertEqual(manifest.read_text(), original_manifest.replace("0.2.0", "1.0.0", 1))
        self.assertEqual(lock.read_text(), original_lock.replace("0.2.0", "1.0.0", 1))

    def test_publisher_does_no_writes_when_plan_is_now_already_published(self):
        tip = self.commit("some change")
        planned = self.plan(tip)
        git(self.root, "tag", "v3.0.1")
        with (patch.dict("os.environ", {"GITHUB_SHA": tip}),
              patch.object(workflow, "ROOT", self.root), patch.object(workflow, "upstream", return_value=(17, tip)),
              patch.object(workflow, "canonical_public_repo"), patch.object(workflow, "main_sha", return_value=tip),
              patch.object(workflow, "read_manifest", return_value=(planned, {})),
              patch.object(workflow, "current_plan", side_effect=lambda sha: self.plan(sha, [release("v3.0.1")])),
              patch.object(workflow, "api") as writes):
            workflow.publish(self.root)
            writes.assert_not_called()

    def test_publisher_stages_before_create_only_tag_and_finishes_after_reservation(self):
        candidate = self.commit("new patch")
        planned = self.plan(candidate)
        asset = workflow.BINARY
        digest = "0" * 64
        path = "/releases/43"
        draft = dict(id=43, tag_name="v3.0.1", target_commitish=candidate, draft=True, prerelease=False)
        staged = draft | {"assets": [dict(name=asset, digest=f"sha256:{digest}", state="uploaded")]}
        ref = dict(ref="refs/tags/v3.0.1", object=dict(type="commit", sha=candidate))
        complete = staged | dict(draft=False, published_at="2026-01-02T00:00:00Z", html_url="release URL")
        for stale in (None, "main", "baseline"):
            with (self.subTest(stale=stale), patch.dict("os.environ", {"GITHUB_SHA": candidate}),
                  patch.object(workflow, "ROOT", self.root),
                  patch.object(workflow, "upstream", return_value=(17, self.base)),
                  patch.object(workflow, "canonical_public_repo"),
                  patch.object(workflow, "main_sha", side_effect=[candidate, candidate,
                                                                 self.base if stale == "main" else candidate]),
                  patch.object(workflow, "exact_merged_pr", return_value={"number": 1}) as merged_pr,
                  patch.object(workflow, "read_manifest", return_value=(planned, {asset: digest})),
                  patch.object(workflow, "current_plan", side_effect=[planned, None if stale == "baseline"
                                                                     else planned]) as plan,
                  patch.object(workflow, "upload_asset") as upload,
                  patch.object(workflow, "api", side_effect=[[], draft, staged] + (
                      [staged, None] if stale else [ref, staged, complete])) as api):
                workflow.publish(self.root)
                upload.assert_called_once_with(path, self.root / asset)
                merged_pr.assert_called_once_with(candidate)
                self.assertEqual(plan.call_args_list, [call(candidate), call(candidate, own_draft_id=43)])
                if stale:
                    self.assertEqual(api.call_args_list[-1], call(path, "--method", "DELETE"))
                else:
                    self.assertEqual(api.call_args_list[-3], call("/git/refs", "--method", "POST", "-f",
                                                                  "ref=refs/tags/v3.0.1", "-f", f"sha={candidate}"))
                    self.assertEqual(api.call_args_list[-1], call(path, "--method", "PATCH", "-F", "draft=false",
                                                                  "-f", "make_latest=true"))


class WorkflowTrust(unittest.TestCase):
    def test_attempt_and_upstream_identity(self):
        run = dict(workflow_id=workflow.BUILD_ID, name=workflow.BUILD_NAME, path=workflow.BUILD_PATH,
                   repository={"full_name": workflow.REPO}, head_repository={"full_name": workflow.REPO},
                   head_sha="a" * 40, head_branch="main", event="push", run_attempt=1, id=1,
                   status="completed", conclusion="success")
        self.assertEqual(workflow.trusted_build(run), (1, "a" * 40))
        for field, value in [("run_attempt", 2), ("workflow_id", workflow.BUILD_ID + 1), ("head_branch", "feature"),
                             ("head_repository", {"full_name": "other/spofify-desktop"}), ("event", "pull_request")]:
            with self.subTest(field=field), self.assertRaises(ValueError):
                workflow.trusted_build(run | {field: value})

    def test_skipped_package_is_a_noop_but_missing_artifact_is_an_error(self):
        job = dict(name=workflow.PACKAGE_JOB, status="completed", conclusion="skipped")
        with (patch.object(workflow, "upstream", return_value=(33, "a" * 40)),
              patch.object(workflow, "paged", side_effect=[[job], [job | {"conclusion": "success"}], []]) as paged,
              patch.object(workflow, "output") as outputs):
            workflow.preflight()
            self.assertEqual(paged.call_count, 1)
            with self.assertRaises(ValueError):
                workflow.preflight()
            outputs.assert_not_called()

    def test_manifest_binds_exact_files_bytes_and_attempt_run(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            version = "4.1.0"
            binary, installer = (directory / name for name in workflow.names(version))
            binary.write_bytes(b"\x7fELF\x02\x01\x01" + b"\x00" * 11 + b"\x3e\x00")
            installer.write_bytes(b"test installer bytes")
            planned = {"sha": "b" * 40, "version": version, "bump": "minor", "baseline": None}
            digests = workflow.asset_digests(directory, version)
            manifest = directory / workflow.MANIFEST
            manifest.write_text(json.dumps({"run_id": 9, "plan": planned, "digests": digests}))
            self.assertEqual(workflow.read_manifest(directory, 9), (planned, digests))
            with self.assertRaisesRegex(ValueError, "triggering run"):
                workflow.read_manifest(directory, 10)
            installer.write_bytes(b"wrong installer bytes")
            with self.assertRaisesRegex(ValueError, "do not match"):
                workflow.read_manifest(directory, 9)


if __name__ == "__main__":
    unittest.main()
