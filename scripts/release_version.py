"""Desktop release version policy, based on Git history and published releases."""
from datetime import datetime
import re
import subprocess
import tomllib

MAX_COMPONENT = 2**32 - 1
BUMPS = ("major", "minor", "patch")


def version_tuple(version):
    if not isinstance(version, str) or not re.fullmatch(
        r"(?:0|[1-9][0-9]{0,9})(?:\.(?:0|[1-9][0-9]{0,9})){2}", version
    ):
        raise ValueError("Expected a stable X.Y.Z version, e.g. 0.1.0")
    parts = tuple(map(int, version.split(".")))
    if any(x > MAX_COMPONENT for x in parts):
        raise ValueError("Version component outside supported range")
    return parts


def sha(value):
    if not isinstance(value, str) or not re.fullmatch(r"[0-9a-f]{40}", value):
        raise ValueError("Expected an exact Git commit SHA")
    return value


def git(root, *args):
    return subprocess.check_output(["git", "-C", root, *args], text=True)


def assert_ancestor(root, ancestor, candidate):
    if subprocess.run(["git", "-C", root, "merge-base", "--is-ancestor",
                       sha(ancestor), sha(candidate)], check=False).returncode != 0:
        raise ValueError(f"{ancestor} is not a resolvable ancestor of {candidate}")


def plan_release(root, candidate, releases, resolve_tag):
    """Return the exact release plan, or None if the stable baseline already has this SHA."""
    if git(root, "rev-parse", "--is-shallow-repository").strip() != "false":
        raise ValueError("Release planning requires complete Git history")
    if git(root, "rev-parse", "--verify", f"{sha(candidate)}^{{commit}}").strip() != candidate:
        raise ValueError("Release candidate is not a commit")

    stable = []
    for release in releases:
        tag = release["tag_name"]
        if tag.startswith("v") and not release["draft"] and not release["prerelease"]:
            try:
                parts = version_tuple(tag[1:])
            except ValueError:
                continue  # Not a stable Desktop release tag.
            stable.append((datetime.strptime(release["published_at"], "%Y-%m-%dT%H:%M:%SZ"), parts, tag))

    base, baseline, revs = (0, 0, 0), None, candidate
    if stable:
        _, base, tag = max(stable)  # Actual published time, not draft creation time or tag ordering.
        baseline = {"tag": tag, "sha": sha(resolve_tag(tag))}
        assert_ancestor(root, baseline["sha"], candidate)
        if baseline["sha"] == candidate:
            return None
        # Normally earlier stable releases are all behind the baseline. Also refuse
        # duplicate commits when the repository has historically published out of order.
        candidate_tags = set(git(root, "tag", "--points-at", candidate).splitlines())
        if any(previous in candidate_tags and resolve_tag(previous) == candidate for _, _, previous in stable):
            return None
        revs = f"{baseline['sha']}..{candidate}"

    index = BUMPS.index("patch")
    # Use Git's actual trailer blocks (case-insensitive key). Validate every explicit value,
    # even if a different commit already requires a major bump.
    fields = git(root, "-c", "trailer.separators=:", "log", "-z",
                 "--format=%H%x00%(trailers:key=Release-Bump,only,unfold)", revs).split("\0")
    for commit, trailers in zip(fields[0::2], fields[1::2]):
        for trailer in trailers.splitlines():
            key, _, value = trailer.partition(":")
            if key.lower() != "release-bump" or value.strip(" \t") not in BUMPS:
                raise ValueError(f"Invalid Release-Bump trailer on {commit}")
            index = min(index, BUMPS.index(value.strip(" \t")))
    version = ".".join(map(str, base[:index] + (base[index] + 1,) + (0,) * (2 - index)))
    parts = version_tuple(version)
    if any(parts <= published for _, published, _ in stable):
        raise ValueError("The next release must exceed every already published stable version")
    if any(release["tag_name"] == f"v{version}" for release in releases):
        raise ValueError(f"Release v{version} already exists (possibly a draft); do not reuse it")
    return {"sha": candidate, "version": version, "bump": BUMPS[index], "baseline": baseline}


def project_version(root):
    package = tomllib.loads((root / "Cargo.toml").read_text())["package"]
    locked = [p["version"] for p in tomllib.loads((root / "Cargo.lock").read_text())["package"]
              if p["name"] == package["name"] and "source" not in p]
    version = package["version"]
    version_tuple(version)
    if package["name"] != "spofify-desktop" or locked != [version]:
        raise ValueError("Cargo.toml and Cargo.lock must agree on the desktop package version")
    return version


def stamp_version(root, version):
    """Rewrite only the Desktop package version lines in the disposable build checkout."""
    version_tuple(version)
    old = project_version(root)

    def replace(block):
        new, count = re.subn(rf'(?m)^version = "{re.escape(old)}"$', f'version = "{version}"', block)
        if count != 1:
            raise ValueError("Expected exactly one Desktop package version line")
        return new

    manifest, lock = root / "Cargo.toml", root / "Cargo.lock"
    manifest_text = manifest.read_text()
    stamped, count = re.subn(r"(?m)^\[package\]\n[^[]*", lambda m: replace(m[0]), manifest_text)
    if count != 1:
        raise ValueError("Expected one explicit Cargo package table")
    blocks = re.split(r"(?m)(?=^\[\[package\]\]$)", lock.read_text())
    for index, block in enumerate(blocks[1:], 1):
        (package,) = tomllib.loads(block)["package"]
        if package["name"] == "spofify-desktop" and "source" not in package:
            blocks[index] = replace(block)
            break
    manifest.write_text(stamped)
    lock.write_text("".join(blocks))
    if project_version(root) != version:
        raise ValueError("Stamped package version does not match the release plan")
