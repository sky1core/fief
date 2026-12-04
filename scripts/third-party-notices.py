#!/usr/bin/python3

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import urlsplit, urlunsplit


ROOT = Path(__file__).resolve().parent.parent
BUNDLE_PACKAGES = ("fief-app", "fief-host")
RULE = "=" * 72
CRATE_LICENSES = ROOT / "scripts" / "licence-texts" / "crates"
NO_UPSTREAM_LICENSE = "UPSTREAM-HAS-NO-LICENCE-FILE"
STANDARD_LICENSES = {
    "MIT": ROOT / "scripts" / "licence-texts" / "MIT.txt",
    "Apache-2.0": ROOT / "LICENSE-APACHE",
}
LICENSE_ID = r"(?:DocumentRef-[A-Za-z0-9.-]+:LicenseRef-)?[A-Za-z0-9.-]+"
REVIEWED_LICENCE_IDS = {
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "BSL-1.0",
    "MIT",
    "MPL-2.0",
    "Unicode-3.0",
    "Unlicense",
    "Zlib",
    "bzip2-1.0.6",
    "LLVM-exception",
}
SOURCE_SUFFIXES = {".rs", ".c", ".cc", ".cpp", ".h", ".hpp", ".m", ".mm"}
SOURCE_COMMENTS = re.compile(
    r"^[ \t]*(?://[^\n]*(?:\n[ \t]*//[^\n]*)*|/\*[\s\S]*?\*/)", re.MULTILINE,
)
COMMENT_PREFIX = re.compile(r"^[ \t]*(?://[/!]*|/\*[*!]*|\*(?!/))?[ \t]*")
COPYRIGHT_LINE = re.compile(r"(?:Copyright\b|SPDX-FileCopyrightText:|©|\(c\))", re.IGNORECASE)
LICENSE_REFERENCE = re.compile(
    r"\bfound\s+in\s+the\s+[`'\"]?([^\s<>`'\"(),]+)[`'\"]?\s+file\b", re.IGNORECASE,
)


def command_output(*args):
    return subprocess.check_output(args, cwd=ROOT, encoding="utf-8")


def bundle_dependencies(cargo):
    host = next(
        line.removeprefix("host: ")
        for line in command_output("rustc", "-vV").splitlines()
        if line.startswith("host: ")
    )
    metadata = json.loads(command_output(
        cargo, "metadata", "--format-version", "1", "--locked",
        "--filter-platform", host,
    ))
    tree = command_output(
        cargo, "tree", "--locked", "--target", host,
        "--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}",
        "-p", BUNDLE_PACKAGES[0], "-p", BUNDLE_PACKAGES[1],
    )
    normal_packages = {tuple(line.split()[:2]) for line in tree.splitlines() if line}
    packages = {package["id"]: package for package in metadata["packages"]}
    members = set(metadata["workspace_members"])
    nodes = {node["id"]: node["deps"] for node in metadata["resolve"]["nodes"]}
    pending = [
        package_id
        for package_id in members
        if packages[package_id]["name"] in BUNDLE_PACKAGES
    ]
    seen = set()
    while pending:
        package_id = pending.pop()
        if package_id in seen:
            continue
        package = packages[package_id]
        if (package["name"], "v" + package["version"]) not in normal_packages:
            continue
        if any("proc-macro" in target["kind"] for target in package["targets"]):
            continue
        seen.add(package_id)
        pending.extend(
            dep["pkg"]
            for dep in nodes[package_id]
            if any(kind["kind"] is None for kind in dep["dep_kinds"])
        )
    return sorted(
        (packages[package_id] for package_id in seen - members),
        key=lambda package: (package["name"], package["version"], package["id"]),
    )


def is_reviewed_licence_expression(expression):
    tokens = iter(re.findall(rf"{LICENSE_ID}\+?|[^\s]", expression))
    open_groups = 0
    expect_licence = True
    can_add_exception = False
    for token in tokens:
        operator = token.upper()
        if expect_licence:
            if token == "(":
                open_groups += 1
                continue
            if token not in REVIEWED_LICENCE_IDS or token == "LLVM-exception":
                return False
            expect_licence = False
            can_add_exception = True
        elif operator in ("AND", "OR", "/"):
            expect_licence = True
        elif operator == "WITH" and can_add_exception:
            exception = next(tokens, None)
            if exception not in REVIEWED_LICENCE_IDS or exception != "LLVM-exception":
                return False
            can_add_exception = False
        elif token == ")" and open_groups:
            open_groups -= 1
            can_add_exception = False
        else:
            return False
    return not expect_licence and open_groups == 0


def check_licences(packages):
    offenders = []
    for package in packages:
        expression = package["license"]
        if expression and is_reviewed_licence_expression(expression):
            continue
        label = f"{package['name']} {package['version']}"
        reported_expression = expression if expression and expression.strip() else "(no licence expression)"
        offenders.append(f"{label}: {reported_expression}")
    if offenders:
        print(
            "Licences not on the reviewed list in bundled third-party packages:",
            *offenders,
            sep="\n",
            file=sys.stderr,
        )
        return 1
    return 0


def is_license(path):
    name = path.name.upper()
    return path.suffix.lower() not in SOURCE_SUFFIXES and (
        name.startswith(("LICENSE", "LICENCE", "COPYING")) or name == "UNLICENSE"
    )


def is_notice(path):
    name = path.name.upper()
    return path.suffix.lower() not in SOURCE_SUFFIXES and (
        name.startswith(("NOTICE", "COPYRIGHT.")) or name == "COPYRIGHT"
    )


def choose_standard_license(expression):
    error = f"no licence file found and no supported licence in {expression!r}"
    if not expression:
        raise ValueError(error)
    tokens = iter(re.findall(rf"{LICENSE_ID}\+?|[^\s]", expression.replace("/", " OR ")))
    token = next(tokens, None)

    def take():
        nonlocal token
        current = token
        token = next(tokens, None)
        return current

    def parse_term():
        term = take()
        if term == "(":
            permitted = parse_or()
            if take() != ")":
                raise ValueError(error)
            return permitted
        if term in (None, "AND", "OR", "WITH") or not re.fullmatch(rf"{LICENSE_ID}\+?", term):
            raise ValueError(error)
        if token == "WITH":
            take()
            exception = take()
            if exception in (None, "AND", "OR", "WITH") or not re.fullmatch(LICENSE_ID, exception):
                raise ValueError(error)
            return set()
        return {term} & STANDARD_LICENSES.keys()

    def parse_and():
        permitted = parse_term()
        while token == "AND":
            take()
            permitted &= parse_term()
        return permitted

    def parse_or():
        permitted = parse_and()
        while token == "OR":
            take()
            permitted |= parse_and()
        return permitted

    permitted = parse_or()
    if token is None:
        for license_id in STANDARD_LICENSES:
            if license_id in permitted:
                return license_id
    raise ValueError(error)


def package_files(directory):
    files = []
    for parent, dirs, names in os.walk(directory):
        dirs[:] = [
            name for name in dirs
            if name != "target" and not name.startswith(".")
            and not Path(parent, name, "Cargo.toml").is_file()
        ]
        files.extend(path for name in names if (path := Path(parent, name)).is_file())
    return sorted(files)


def notice_files(package, directory, shipped):
    files = {path for path in shipped if is_license(path) or is_notice(path)}
    declared = package["license_file"]
    declared_path = Path(os.path.abspath(directory / declared)) if declared else None
    if declared_path is not None:
        if not declared_path.is_file():
            raise ValueError(f"declared licence file is missing ({declared})")
        files.add(declared_path)
    has_license = any(
        path.parent == directory and (path == declared_path or is_license(path))
        for path in files
    )
    if (package["source"] or "").startswith("git+"):
        checkout = next(
            (parent for parent in (directory, *directory.parents)
             if (parent / ".git").exists()),
            None,
        )
        if checkout is not None:
            while directory != checkout:
                directory = directory.parent
                inherited = {
                    path for path in directory.iterdir()
                    if (is_notice(path) or (not has_license and (
                        path == declared_path or is_license(path)
                    )))
                    and path.is_file()
                }
                files.update(inherited)
                has_license = has_license or any(
                    path == declared_path or is_license(path) for path in inherited
                )
    return files, has_license


def source_location(package):
    source = package["source"]
    if source in (
        "registry+https://github.com/rust-lang/crates.io-index",
        "sparse+https://index.crates.io/",
    ):
        return f"https://crates.io/crates/{package['name']}/{package['version']}"
    if source and source.startswith("git+"):
        repo = urlsplit(source.removeprefix("git+"))
        if repo.fragment:
            url = urlunsplit((repo.scheme, repo.netloc, repo.path, "", ""))
            return f"{url} (commit {repo.fragment})"
    raise ValueError(f"could not determine a source location from {source!r}")


def source_attribution(files):
    copyrights = set()
    references = set()
    for path in files:
        if path.suffix.lower() not in SOURCE_SUFFIXES:
            continue
        source = path.read_text(encoding="utf-8")
        for comment in SOURCE_COMMENTS.finditer(source):
            lines = comment[0].splitlines()
            bodies = [COMMENT_PREFIX.sub("", line) for line in lines]
            copyrights.update(line for line, body in zip(lines, bodies) if COPYRIGHT_LINE.match(body))
            body = " ".join(bodies)
            if re.search(r"\blicen[cs]e\b", body, re.IGNORECASE):
                references.update(LICENSE_REFERENCE.findall(body))
    return sorted(copyrights), sorted(references)


def licence_text(path):
    content = path.read_bytes()
    if not content.strip():
        raise ValueError(f"empty licence or notice file ({path.name})")
    return content


def matches_license_reference(path, directory, reference):
    if path.relative_to(directory).as_posix() == reference:
        return True
    name = path.name.casefold()
    reference = reference.casefold()
    extension_prefix = reference + "."
    return name == reference or (name.startswith(extension_prefix) and len(name) > len(extension_prefix))


def write_notices(packages):
    if not CRATE_LICENSES.is_dir():
        print(f"Missing licence directory: {CRATE_LICENSES.relative_to(ROOT)}/", file=sys.stderr)
        return 1

    texts = {}
    errors = []
    for package in packages:
        label = f"{package['name']} {package['version']}"
        directory = Path(package["manifest_path"]).parent
        try:
            source = f"  Source: {source_location(package)}"
            shipped = package_files(directory)
            files, has_license = notice_files(package, directory, shipped)
            copyrights, references = source_attribution(shipped)
            copies_dir = CRATE_LICENSES / f"{package['name']}-{package['version']}"
            marker = copies_dir / NO_UPSTREAM_LICENSE
            copies = sorted(
                path for path in copies_dir.rglob("*") if path.is_file() and path != marker
            )
            missing_references = []
            for reference in references:
                matches = [path for path in shipped if matches_license_reference(
                    path, directory, reference,
                )]
                if not matches and not any(
                    matches_license_reference(path, copies_dir, reference) for path in copies
                ):
                    missing_references.append(reference)
                if not has_license:
                    files.update(matches)
            if missing_references:
                raise ValueError(f"missing referenced licence file ({', '.join(missing_references)})")

            file_labels = {
                path: f"{path.relative_to(copies_dir)}, checked-in copy"
                for path in copies
            }
            attribution = []
            if not has_license:
                if not copies_dir.is_dir():
                    raise ValueError(f"add licence directory {copies_dir.relative_to(ROOT)}/")
                if not copies and not marker.is_file():
                    raise ValueError(f"no licence files in {copies_dir.relative_to(ROOT)}/")

                attribution.append("  The crate does not ship a licence file.")
                license_id = choose_standard_license(package["license"])
                file_labels[STANDARD_LICENSES[license_id]] = f"standard {license_id} text"
                attribution.append(f"  Chosen declared licence is {license_id}.")
                if package["authors"]:
                    attribution.append("  Manifest authors: " + ", ".join(package["authors"]))
                attribution.extend(copyrights)

            file_labels.update((path, os.path.relpath(path, directory)) for path in sorted(files))
            for path, filename in file_labels.items():
                license_label = package["license"] or package["license_file"]
                entry = f"- {label} ({filename})"
                if license_label:
                    entry += f" [{license_label}]"
                content = licence_text(path)
                texts.setdefault(content, []).append("\n".join((entry, source, *attribution)))
                attribution = []
        except (OSError, ValueError) as error:
            errors.append(f"{label}: {error}")

    if errors:
        print(
            f"Could not provide licence files for {len(errors)} of {len(packages)} "
            "third-party packages:",
            *errors,
            sep="\n",
            file=sys.stderr,
        )
        return 1

    output = sys.stdout.buffer
    output.write(f"Fief third-party notices\n{len(packages)} packages\n".encode())
    for content, entries in texts.items():
        heading = "\n".join(("", RULE, *entries, "", ""))
        output.write(heading.encode())
        output.write(content)
        output.write(b"\n")
    output.write(f"\n{RULE}\n".encode())
    return 0


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--check-licences", action="store_true")
    parser.add_argument("cargo", nargs="?", default=os.environ.get("CARGO", "cargo"))
    args = parser.parse_args()
    try:
        packages = bundle_dependencies(args.cargo)
        if args.check_licences:
            sys.exit(check_licences(packages))
        sys.exit(write_notices(packages))
    except (OSError, subprocess.CalledProcessError) as error:
        action = "check licences" if args.check_licences else "generate third-party notices"
        sys.exit(f"Could not {action}: {error}")
