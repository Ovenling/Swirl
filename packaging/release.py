"""Prepare, assemble and publish the packages built by release.yml."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import time
import tomllib


TARGETS = {
    "debian13": ("deb", "debian:13"),
    "ubuntu2604": ("deb", "ubuntu:26.04"),
    "fedora44": ("rpm", "fedora:44"),
}
NIX_PACKAGES = ["swirl", "swirl-gnome", "gnome-shell-extension-swirl"]
SETTINGS = Path(".github/release.json")


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def capture(*args):
    return subprocess.check_output(args, text=True).strip()


def digest(path):
    require(path.is_file() and not path.is_symlink() and path.stat().st_size,
            f"Missing, empty or invalid artifact: {path.name}")
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def write_json(path, data):
    path.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")


def inputs():
    settings = json.loads(SETTINGS.read_text())
    manifest = tomllib.loads(Path("Cargo.toml").read_text())
    version = manifest["workspace"]["package"]["version"]
    require(re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", version),
            "The Cargo workspace version must be a stable three-part version")
    require(all(int(part) <= 65535 for part in version.split(".")),
            "Windows version components cannot exceed 65535")
    require(settings["app"] == "swirl"
            and sorted(settings["native"]) == sorted(TARGETS)
            and sorted(settings["nixPackages"]) == sorted(NIX_PACKAGES),
            "Invalid Linux release targets")
    return settings, version, capture("git", "rev-parse", "HEAD")


def plan():
    settings, version, commit = inputs()
    require(os.environ["GITHUB_EVENT_NAME"] == "push"
            and os.environ["GITHUB_REF"] == f"refs/tags/v{version}",
            f"Expected a push of the exact tag v{version}")
    require(capture("git", "rev-parse", "--verify", os.environ["GITHUB_SHA"] + "^{commit}") == commit,
            "The checked-out commit differs from the tag push")
    native = [
        {"target": target, "format": TARGETS[target][0], "image": TARGETS[target][1]}
        for target in settings["native"]
    ]
    with open(os.environ["GITHUB_OUTPUT"], "a") as stream:
        print(f'app={settings["app"]}', file=stream)
        print(f"version={version}", file=stream)
        print(f"commit={commit}", file=stream)
        print(f"native={json.dumps(native)}", file=stream)
        print(f'packages={json.dumps(settings["nixPackages"])}', file=stream)


def check_source():
    settings, version, commit = inputs()
    require(os.environ["COMMIT"] == commit, "The checkout differs from the prepared commit")
    require(os.environ["VERSION"] == version, "The workspace version differs from the prepared version")
    return settings, version, commit


def package_name(target, version):
    if TARGETS[target][0] == "deb":
        return f"swirl_{version}-1+{target}_amd64.deb"
    return f"swirl-{version}-1.fc{target.removeprefix('fedora')}.x86_64.rpm"


def package_asset(target, version):
    # GitHub replaces '+' in Debian release asset names.
    return package_name(target, version).replace("+", "-")


def check_files(directory, names):
    require(directory.is_dir() and not directory.is_symlink(),
            f"Missing or invalid artifact directory: {directory.name}")
    paths = list(directory.iterdir())
    require({path.name for path in paths} == set(names)
            and not any(path.is_symlink() for path in paths),
            f"Missing or unexpected files in {directory.name}")


def collect(source, destination, format_name, target, image, image_id):
    _, version, commit = check_source()
    require(target in TARGETS and TARGETS[target][0] == format_name,
            f"Unexpected package format for {target}")
    name = package_name(target, version)
    check_files(source, [name])
    asset = package_asset(target, version)
    checksum = digest(source / name)
    destination.mkdir()
    shutil.copyfile(source / name, destination / asset)
    write_json(destination / "build.json", {
        "target": target, "image": image, "imageId": image_id,
        "version": version, "commit": commit, "sha256": {asset: checksum},
    })


def windows_identity(version, commit):
    return {
        "system": "x86_64-windows", "name": f"Swirl-{version}-x64-setup.exe",
        "version": version, "commit": commit,
    }


def collect_windows(artifact, destination, version, commit):
    identity = windows_identity(version, commit)
    name = identity["name"]
    check_files(artifact, [name, "SHA256SUMS", "build.json"])
    checksum = digest(artifact / name)
    require(checksum == os.environ.get("WINDOWS_SHA256"),
            "Windows installer differs from the verified build")
    require((artifact / "SHA256SUMS").read_text() == f"{checksum}  {name}\n",
            "Windows installer checksum mismatch")
    metadata = {**identity, "sha256": checksum}
    require(json.loads((artifact / "build.json").read_text()) == metadata,
            "Windows installer metadata mismatch")
    shutil.copyfile(artifact / name, destination / name)
    return metadata


def verify_native(build, target, version, commit, checksum):
    name = package_asset(target, version)
    require(build["target"] == target and build["commit"] == commit
            and build["version"] == version, f"Invalid build metadata for {target}")
    require(re.fullmatch(r"[^@]+@sha256:[a-f0-9]{64}", build["image"])
            and re.fullmatch(r"sha256:[a-f0-9]{64}", build["imageId"]),
            f"Missing container digest for {target}")
    require(build["sha256"] == {name: checksum}, f"Digest mismatch for {name}")


def verify_nix(builds, version):
    outputs = []
    for build in builds:
        match = re.fullmatch(r"/nix/store/[a-z0-9]{32}-(.+)", build["outputs"]["out"])
        require(match, "Invalid Nix store path")
        outputs.append(match[1])
    expected = [f"{name}-{version}" for name in NIX_PACKAGES]
    require(sorted(outputs) == sorted(expected), "Missing, invalid or wrong-version Nix build outputs")


def assemble(source, destination, sbom):
    settings, version, commit = check_source()
    require(os.environ["APP"] == settings["app"], "Unexpected release project")
    require(sbom.is_file() and not sbom.is_symlink()
            and json.loads(sbom.read_text()).get("spdxVersion", "").startswith("SPDX-"),
            "Missing SPDX source SBOM")
    check_files(source, ["build-nix", "build-windows",
                         *(f"build-native-{target}" for target in settings["native"])])
    destination.mkdir()
    windows = collect_windows(source / "build-windows", destination, version, commit)
    builds = []
    for target in settings["native"]:
        artifact = source / f"build-native-{target}"
        name = package_asset(target, version)
        check_files(artifact, [name, "build.json"])
        build = json.loads((artifact / "build.json").read_text())
        verify_native(build, target, version, commit, digest(artifact / name))
        shutil.copyfile(artifact / name, destination / name)
        builds.append(build)

    nix_dir = source / "build-nix"
    check_files(nix_dir, ["nix-build.json"])
    nix = json.loads((nix_dir / "nix-build.json").read_text())
    verify_nix(nix, version)


    prefix = f'{settings["app"]}-{version}-source'
    archive = destination / f"{prefix}.tar.gz"
    with archive.open("wb") as stream:
        subprocess.run(["git", "archive", "--format=tar.gz", f"--prefix={prefix}/", commit],
                       stdout=stream, check=True)
    shutil.copyfile(sbom, destination / "source.spdx.json")
    write_json(destination / "release-manifest.json", {
        "repository": os.environ["GITHUB_REPOSITORY"],
        "workflowRun": os.environ["GITHUB_RUN_ID"],
        "commit": commit,
        "version": version,
        "source": {"name": archive.name, "sha256": digest(archive)},
        "sbom": {"name": "source.spdx.json", "sha256": digest(sbom)},
        "nix": {"system": "x86_64-linux", "builds": nix},
        "native": builds,
        "windows": windows,
    })
    hashes = {path.name: digest(path) for path in destination.iterdir()}
    (destination / "SHA256SUMS").write_text(checksum_list(hashes))


def checksum_list(hashes):
    return "".join(f"{hashes[name]}  {name}\n" for name in sorted(hashes))


def release_assets(directory, settings, version, commit):
    archive = f'{settings["app"]}-{version}-source.tar.gz'
    windows = windows_identity(version, commit)
    names = {
        *(package_asset(target, version) for target in settings["native"]),
        windows["name"],
        archive, "source.spdx.json", "release-manifest.json",
    }
    check_files(directory, names | {"SHA256SUMS"})
    checksums = directory / "SHA256SUMS"
    checksum = digest(checksums)
    require(checksum == os.environ.get("RELEASE_SHA256"),
            "SHA256SUMS differs from the verified assembly")
    hashes = {name: digest(directory / name) for name in names}
    require(checksums.read_bytes() == checksum_list(hashes).encode(),
            "Release files do not match SHA256SUMS")

    manifest = json.loads((directory / "release-manifest.json").read_text())
    require(manifest["repository"] == os.environ["GITHUB_REPOSITORY"]
            and manifest["workflowRun"] == os.environ["GITHUB_RUN_ID"]
            and manifest["commit"] == commit and manifest["version"] == version,
            "Release manifest differs from the prepared build")
    require(manifest["source"] == {"name": archive, "sha256": hashes[archive]}
            and manifest["sbom"] == {"name": "source.spdx.json", "sha256": hashes["source.spdx.json"]},
            "Source or SBOM differs from the release manifest")
    require(manifest["windows"] == {**windows, "sha256": hashes[windows["name"]]},
            "Windows installer differs from the release manifest")
    require(manifest["nix"]["system"] == "x86_64-linux", "Unexpected Nix system")
    verify_nix(manifest["nix"]["builds"], version)
    require(len(manifest["native"]) == len(settings["native"]), "Incomplete native package inventory")
    for build, target in zip(manifest["native"], settings["native"]):
        name = package_asset(target, version)
        verify_native(build, target, version, commit, hashes[name])
    hashes[checksums.name] = checksum
    return {name: f"sha256:{value}" for name, value in hashes.items()}


def api(path, *args):
    return json.loads(capture("gh", "api", path, *args))


def verify_tag(repo, tag, commit):
    target = api(f"repos/{repo}/git/ref/tags/{tag}")["object"]
    while target["type"] == "tag":
        target = api(f"repos/{repo}/git/tags/{target['sha']}")["object"]
    require(target["type"] == "commit" and target["sha"] == commit,
            f"{tag} no longer refers to the built commit")


def find_release(repo, tag):
    pages = api(f"repos/{repo}/releases?per_page=100", "--paginate", "--slurp")
    matches = [release for page in pages for release in page if release["tag_name"] == tag]
    require(len(matches) <= 1, f"Found multiple releases for {tag}")
    return matches[0] if matches else None


# GitHub can acknowledge creation before the draft or attestation is readable.
RETRY_DELAYS = (2, 4, 8, 16, 30, 30, 30)


def wait_for_draft(repo, tag):
    for delay in (0, *RETRY_DELAYS):
        if delay:
            print(f"Waiting {delay}s for GitHub to list the {tag} draft", flush=True)
            time.sleep(delay)
        release = find_release(repo, tag)
        if release is not None:
            return release
    raise SystemExit(f"GitHub did not return the draft release for {tag}")


def verify_attestation(repo, tag):
    command = ["gh", "release", "verify", tag, "--repo", repo]
    for delay in (0, *RETRY_DELAYS):
        if delay:
            print(f"Waiting {delay}s for the {tag} release attestation", flush=True)
            time.sleep(delay)
        try:
            result = subprocess.run(command, check=True, stderr=subprocess.PIPE, text=True)
        except subprocess.CalledProcessError as error:
            message = (error.stderr or "").strip()
            if f"no attestations for tag {tag}" not in message:
                raise SystemExit(message or str(error)) from error
        else:
            if result.stderr:
                print(result.stderr, end="")
            return
    raise SystemExit(f"GitHub did not return a release attestation for {tag}")


def verify_assets(repo, release_id, expected):
    pages = api(f"repos/{repo}/releases/{release_id}/assets?per_page=100", "--paginate", "--slurp")
    found = set()
    for page in pages:
        for asset in page:
            name = asset["name"]
            require(asset["state"] == "uploaded" and name not in found
                    and name in expected and asset.get("digest") == expected[name],
                    f"Asset {name} on GitHub is unexpected or differs from the build")
            found.add(name)
    return expected.keys() - found


def publish(directory):
    settings, version, commit = check_source()
    repo = os.environ["GITHUB_REPOSITORY"]
    tag = f"v{version}"
    require(os.environ["GITHUB_EVENT_NAME"] == "push" and os.environ["GITHUB_REF_NAME"] == tag
            and os.environ["GITHUB_REF"] == f"refs/tags/{tag}",
            f"Publication requires a push of the exact tag {tag}")
    expected = release_assets(directory, settings, version, commit)
    verify_tag(repo, tag, commit)
    release = find_release(repo, tag)
    if release is None:
        subprocess.run(["gh", "release", "create", tag, "--repo", repo, "--verify-tag",
                        "--draft", "--generate-notes"], check=True)
        release = wait_for_draft(repo, tag)
    require(release["draft"] and not release["prerelease"], f"{tag} is not a stable release draft")
    release_id = release["id"]
    missing = verify_assets(repo, release_id, expected)
    if missing:
        subprocess.run(["gh", "release", "upload", tag, "--repo", repo,
                        *(str(directory / name) for name in sorted(missing))], check=True)

    # Publishing locks the tag and every asset. Recheck the draft before this step.
    draft = wait_for_draft(repo, tag)
    require(draft["id"] == release_id and draft["draft"] and not draft["prerelease"],
            f"The draft for {tag} changed during upload")
    require(not verify_assets(repo, release_id, expected), "Draft is missing release assets")
    verify_tag(repo, tag, commit)
    published = api(f"repos/{repo}/releases/{release_id}", "--method", "PATCH", "-F", "draft=false")
    require(published["id"] == release_id and published["tag_name"] == tag
            and published["immutable"] is True and not published["draft"],
            "GitHub did not return the expected immutable published release")
    verify_tag(repo, tag, commit)
    require(not verify_assets(repo, release_id, expected), "Published assets are incomplete")
    verify_attestation(repo, tag)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("plan")
    collection = commands.add_parser("collect")
    collection.add_argument("source", type=Path)
    collection.add_argument("destination", type=Path)
    for name in ("format_name", "target", "image", "image_id"):
        collection.add_argument(name)
    assembly = commands.add_parser("assemble")
    assembly.add_argument("source", type=Path)
    assembly.add_argument("destination", type=Path)
    assembly.add_argument("sbom", type=Path)
    publication = commands.add_parser("publish")
    publication.add_argument("directory", type=Path)
    args = vars(parser.parse_args())
    command = args.pop("command")
    {"plan": plan, "collect": collect, "assemble": assemble, "publish": publish}[command](**args)


if __name__ == "__main__":
    main()
