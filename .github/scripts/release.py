"""Prepare release changes and read release metadata for GitHub Actions."""

import argparse
from pathlib import Path
import re
import subprocess
import tomllib


MANIFEST = Path("Cargo.toml")
PLUGIN_TEMPLATE = Path("plugin_template/_Cargo.toml")
CHANGELOG = Path("CHANGELOG.md")


def stable_version(version):
    if not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", version):
        raise ValueError(f"Expected a stable version MAJOR.MINOR.PATCH, got {version!r}")
    return tuple(map(int, version.split(".")))


def package_version(manifest):
    return tomllib.loads(manifest)["package"]["version"]


def require_version_bump(previous, version):
    if stable_version(version) <= stable_version(previous):
        raise ValueError(f"Release version {version} must be greater than {previous}")


def section(changelog, name):
    return re.search(
        rf"^## \[{re.escape(name)}\][ \t]*\n(.*?)(?=^##[ \t]|\Z)",
        changelog,
        re.MULTILINE | re.DOTALL,
    )


def update_version(path, key, version):
    updated, count = re.subn(
        rf'^{re.escape(key)} = "[^"\n]+"$',
        f'{key} = "{version}"',
        path.read_text(encoding="utf-8"),
        flags=re.MULTILINE,
    )
    if count != 1:
        raise ValueError(f"Expected one {key} entry in {path}, found {count}")
    return updated


def prepare(version):
    require_version_bump(package_version(MANIFEST.read_text(encoding="utf-8")), version)
    changelog = CHANGELOG.read_text(encoding="utf-8")
    unreleased = section(changelog, "UNRELEASED")
    if unreleased is None:
        raise ValueError(f"Missing [UNRELEASED] section in {CHANGELOG}")
    if section(changelog, version) is not None:
        raise ValueError(f"{CHANGELOG} already has a section for {version}")

    manifest = update_version(MANIFEST, "version", version)
    template = update_version(PLUGIN_TEMPLATE, "picodata-pike", version)
    changelog = (
        changelog[:unreleased.start(1)]
        + f"\n## [{version}]\n\n"
        + unreleased.group(1).lstrip("\n")
        + changelog[unreleased.end(1):]
    )
    MANIFEST.write_text(manifest, encoding="utf-8")
    PLUGIN_TEMPLATE.write_text(template, encoding="utf-8")
    CHANGELOG.write_text(changelog, encoding="utf-8")


def detect(before):
    if before == "0" * 40:
        return
    try:
        old_manifest = subprocess.check_output(
            ["git", "show", f"{before}:{MANIFEST}"],
            encoding="utf-8",
            stderr=subprocess.PIPE,
        )
    except subprocess.CalledProcessError as error:
        raise ValueError(
            f"Cannot read {MANIFEST} at previous commit {before}: "
            f"{error.stderr.strip()}. Release version cannot be determined."
        ) from error
    previous = package_version(old_manifest)
    version = package_version(MANIFEST.read_text(encoding="utf-8"))
    if version != previous:
        require_version_bump(previous, version)
        print(f"version={version}")


def notes(version):
    stable_version(version)
    if package_version(MANIFEST.read_text(encoding="utf-8")) != version:
        raise ValueError(f"{MANIFEST} does not match release version {version}")
    template = tomllib.loads(PLUGIN_TEMPLATE.read_text(encoding="utf-8"))
    if template["build-dependencies"]["picodata-pike"] != version:
        raise ValueError(f"{PLUGIN_TEMPLATE} does not match release version {version}")
    release_section = section(CHANGELOG.read_text(encoding="utf-8"), version)
    if release_section is None:
        raise ValueError(f"Missing [{version}] section in {CHANGELOG}")
    body = release_section.group(1).strip()
    if body:
        print(body)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("prepare").add_argument("version")
    commands.add_parser("detect").add_argument("before")
    commands.add_parser("notes").add_argument("version")
    args = parser.parse_args()

    try:
        if args.command == "prepare":
            prepare(args.version)
        elif args.command == "detect":
            detect(args.before)
        else:
            notes(args.version)
    except (ValueError, KeyError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
