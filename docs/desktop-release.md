# Desktop releases

## Publish

Merging a PR into `main` on [Baizey/spofify-desktop](https://github.com/Baizey/spofify-desktop) starts the release build. The exact candidate must pass the Linux package tests and installer smoke test before it can publish. A newer run supersedes in-progress builds. Direct pushes and runs on other branches or repositories do not release.

For a non-patch bump, add a Git trailer such as `Release-Bump: minor` after a blank line at the end of the commit message. With squash merging, put it in the final squash commit message; with a merge commit, it can be on any reachable unreleased commit. The trailer key is case-insensitive, but the values below must be lowercase. Invalid values stop the release.

| Choice | Use for | From `1.2.3` | First release |
| --- | --- | --- | --- |
| `major` | Breaking changes | `2.0.0` | `1.0.0` |
| `minor` | Backward-compatible features | `1.3.0` | `0.1.0` |
| `patch` | Backward-compatible fixes | `1.2.4` | `0.0.1` |

Desktop applies one bump: the strongest trailer across the complete Git range after the last published stable release's exact tag commit. Commits without a trailer default to patch. Drafts, prereleases, and bare tags do not advance the baseline; no published stable history starts at `0.0.0`. A missing or unrelated baseline tag stops the release. A commit already covered by its own stable release is not published again. The build stamps the planned version into the package and lockfile only in its disposable checkout; do not make a source version commit just to release.

To retry after a transient failure, use **Actions → Desktop release → Run workflow** on `main`. A new dispatch plans from the latest eligible `main` using the same rules, with no override. Do not use **Re-run jobs** on an old build or publisher.

The workflow builds and smoke-tests the Linux x86-64 installer on Ubuntu 24.04. It uploads exactly two assets to the same release: `spofify-desktop-VERSION-linux-x86_64.tar.gz` for installation and `spofify-desktop-linux-x86_64` for in-app updates.

## Protect the release channel

The canonical repository must be public so users can fetch updates without an account. The workflow checks that it is on `main` in that repository and uses the built-in GitHub Actions token to publish; no PAT, extra repository, or custom signing setup is needed.

1. In **Settings → Environments**, create `desktop-release`. Under **Deployment branches and tags**, select **Selected branches and tags** and allow only the `main` branch. Do not configure required reviewers or a wait timer.
2. In **Settings → Rules → Rulesets**, create an active tag ruleset targeting `v*`. Enable **Restrict updates** and **Restrict deletions**, but leave creation unrestricted so the workflow can reserve tags. Limit any bypass to trusted maintainers recovering a failed, never-public release.

Use this workflow as the only writer of Desktop stable releases. A separate publisher runs code from its own canonical `main` snapshot, accepts only the original successful canonical build and its run-bound artifact, and confirms the packaged commit came from a merged main PR. It replans from published history, verifies the asset digests without running the binary, and stages the two assets in a draft before reserving the create-only tag at the packaged commit. The planner and publisher share a lock. A new build never cancels a publisher. The publisher checks canonical `main` just before drafting and again before reserving the tag. If `main` advances during staging, it discards its untagged draft. GitHub cannot check `main` and reserve the tag atomically, so `main` can still advance in that window. Once the tag is reserved, publication finishes before a newer build can plan.

If publication fails, inspect the publisher log and the version's draft and exact tag on GitHub. If the release is already public, do not delete, retarget, or reuse it. If only a draft exists and it is confirmed never public, a maintainer can remove that exact draft and dispatch again. If a tag was reserved but the release never went public, the tag must also be removed by a maintainer authorized by the existing tag ruleset before retrying. If nobody has that authority, escalate to the repository owner; automation will not bypass the rules, reuse the tag, or skip the planned version. To replace a publicly released build, merge a correction and publish a higher version; in-app updates do not roll back.

## Install and update

For a first install or a manual update, download the installer archive from the [official GitHub Releases page](https://github.com/Baizey/spofify-desktop/releases), extract it, and run `bash install.sh` in the extracted directory. Open **Spofify** from the app menu. No root access or Rust installation is needed.

The updater is enabled for optimized Linux x86-64 builds running from the release installer’s managed location, not debug builds or ordinary system installations. It checks for and installs verified updates in the background at startup, even before sign-in, and checks periodically while online. Both requests are anonymous and go to GitHub, never to the Spofify server. The updater waits until it knows the saved mode. **Work offline** prevents update checks and cancels work in progress; if the saved mode cannot be read, the updater waits for an authorized return online or sign-in.

When an update has been installed, a notice asks you to quit and reopen Spofify to use it. The app does not restart itself or interrupt playback. Transient failures get a limited number of retries in the background. If you need to update manually, close Spofify and rerun the installer from the official Releases page. Your settings, sign-in, and saved music stay in place.

The updater trusts the publisher of `Baizey/spofify-desktop` and GitHub. It reads release metadata over HTTPS and checks the downloaded executable against the SHA-256 digest GitHub reports for that asset. This detects a mismatch with the published asset; it is not an independent signature and does not protect against a compromised publisher or GitHub. The app does not verify the installer archive.
