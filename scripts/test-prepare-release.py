#!/usr/bin/env python3
"""Runs scripts/prepare-release.py on a copy of the files it changes, for a release, release
candidates and the release after them, and checks what it wrote. CI runs it.

The copy is made a fixture first, so the checks hold wherever the checkout is (just after a
release, with an empty "Unreleased"; at a candidate; between releases): Cargo.toml is set to the
newest release in CHANGELOG.md (the one the docs pin), candidates' sections are removed, and
"Unreleased" holds the notes below.

    python3 scripts/test-prepare-release.py
"""
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile

root = pathlib.Path(__file__).resolve().parent.parent
FILES = [
    "Cargo.toml", "CHANGELOG.md", "SECURITY.md", "packaging/supported-lines.txt",
    "docs/installation.md", "docs/rust.md", "docs/deployment.md", "docs/platforms.md",
    "site/index.html", "scripts/prepare-release.py",
]
failures = []
NOTES = "### Added\n\n- A note to release.\n\n### Fixed\n\n- Another one."
SECTION = r"(?m)^## \[(\d+\.\d+\.\d+(?:-rc\.\d+)?)\]"


def check(ok, what):
    if not ok:
        failures.append(what)
        print(f"FAIL: {what}", file=sys.stderr)


def last_release(text):
    found = [v for v in re.findall(SECTION, text) if "-" not in v]
    return max(found, key=lambda v: tuple(map(int, v.split("."))))


def copy():
    tmp = pathlib.Path(tempfile.mkdtemp())
    for name in FILES:
        (tmp / name).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(root / name, tmp / name)
    log = (tmp / "CHANGELOG.md").read_text()
    # no candidates' sections, and known notes under "Unreleased"
    log = re.sub(r"(?ms)^## \[\d+\.\d+\.\d+-rc\.\d+\][^\n]*\n.*?(?=^## \[|^\[Unreleased\]: )", "", log)
    log = re.sub(r"(?m)^\[\d+\.\d+\.\d+-rc\.\d+\]: .*\n", "", log)
    log = re.sub(r"(?ms)(^## \[Unreleased\]\n).*?(?=^## \[)", lambda m: m.group(1) + "\n" + NOTES + "\n\n", log, count=1)
    (tmp / "CHANGELOG.md").write_text(log)
    cargo_toml = (tmp / "Cargo.toml").read_text()
    (tmp / "Cargo.toml").write_text(
        re.sub(r'(?m)^version = "[^"]+"', f'version = "{last_release(log)}"', cargo_toml, count=1))
    return tmp


def run(tmp, version, date="2027-01-15", ok=True):
    done = subprocess.run([sys.executable, str(tmp / "scripts/prepare-release.py"), version, "--date", date],
                          capture_output=True, text=True)
    check((done.returncode == 0) == ok, f"{version}: exit {done.returncode}: {done.stdout}{done.stderr}")
    return done.stdout + done.stderr


def read(tmp, name):
    return (tmp / name).read_text()


def cargo(tmp):
    return re.search(r'(?m)^version = "([^"]+)"', read(tmp, "Cargo.toml")).group(1)


def section(text, version):
    """The body of a changelog section, or None."""
    m = re.search(rf"(?ms)^## \[{re.escape(version)}\][^\n]*\n(.*?)(?=^## \[|^\[Unreleased\]: )", text)
    return m.group(1).strip() if m else None


def main():
    base = cargo(copy())
    major, minor, _ = map(int, base.split("."))
    nxt = f"{major}.{minor + 1}.0"
    lines_before = read(copy(), "packaging/supported-lines.txt")

    # a release candidate, a second one, then the release
    tmp, fresh = copy(), copy()
    unreleased = section(read(tmp, "CHANGELOG.md"), "Unreleased")
    check(unreleased == NOTES, f"the fixture's notes are under Unreleased: {unreleased!r}")
    out = run(tmp, f"{nxt}-rc.1")
    log = read(tmp, "CHANGELOG.md")
    check(cargo(tmp) == f"{nxt}-rc.1", f"Cargo.toml says {nxt}-rc.1: {cargo(tmp)}")
    check(section(log, f"{nxt}-rc.1") == unreleased, "rc.1's section has the Unreleased notes")
    check(section(log, "Unreleased") == unreleased, "the notes stay under Unreleased")
    check(f"[{nxt}-rc.1]: " in log and f"v{base}...v{nxt}-rc.1" in log, f"rc.1's compare link: {out}")
    check(read(tmp, "packaging/supported-lines.txt") == lines_before, "a candidate adds no supported line")
    pinned = ["docs/installation.md", "docs/rust.md", "docs/deployment.md", "docs/platforms.md", "site/index.html"]
    check(all(read(tmp, name) == read(fresh, name) for name in pinned),
          "a candidate leaves the pins and the home page alone")
    run(tmp, f"{nxt}-rc.1", ok=False)  # the same one twice
    run(tmp, f"{nxt}-rc.2", date="2027-01-20")
    log = read(tmp, "CHANGELOG.md")
    check(log.index(f"## [{nxt}-rc.2]") < log.index(f"## [{nxt}-rc.1]"), "rc.2 comes above rc.1")
    check(section(log, "Unreleased") == unreleased, "the notes still stay under Unreleased")

    out = run(tmp, nxt, date="2027-01-25")
    log = read(tmp, "CHANGELOG.md")
    check(cargo(tmp) == nxt, f"Cargo.toml says {nxt}")
    check(f"-rc." not in log.split("[Unreleased]: ")[0], "the release drops its candidates' sections")
    check(section(log, nxt) == unreleased, "the release's section has the notes")
    check(section(log, "Unreleased") == "", "Unreleased is empty after the release")
    check(f"[{nxt}]: " in log and f"v{base}...v{nxt}" in log, "the release compares with the one before")
    check(f"{major}.{minor + 1}  " in read(tmp, "packaging/supported-lines.txt"),
          f"the new line is supported: {read(tmp, 'packaging/supported-lines.txt')}")
    check(nxt in read(tmp, "docs/installation.md"), f"the pins move to {nxt}: {out}")
    lines = read(tmp, "packaging/supported-lines.txt")
    check(f"\n{major}.{minor}  " not in lines, f"the new minor replaces the previous line: {lines}")
    check(f"| {major}.{minor}.x and older | ❌ |" in read(tmp, "SECURITY.md"),
          "SECURITY.md no longer supports the previous minor")

    # a new major leaves the previous major's line three months, then a minor of it keeps that
    tmp = copy()
    run(tmp, f"{major + 1}.0.0", date="2027-01-31")
    lines = read(tmp, "packaging/supported-lines.txt")
    check(f"\n{major + 1}.0  -" in lines and f"\n{major}.{minor}  2027-04-30" in lines,
          f"the previous major's line ends three months later: {lines}")
    check(f"| {major}.{minor}.x | ✅ until April 30, 2027, three months after {major + 1}.0.0 |"
          in read(tmp, "SECURITY.md"), "SECURITY.md gives the previous major's end date")
    (tmp / "CHANGELOG.md").write_text(read(tmp, "CHANGELOG.md").replace(
        "## [Unreleased]\n", "## [Unreleased]\n\n### Added\n\n- A feature.\n", 1))
    run(tmp, f"{major + 1}.1.0", date="2027-02-15")
    lines = read(tmp, "packaging/supported-lines.txt")
    check(f"\n{major + 1}.1  -" in lines and f"\n{major + 1}.0  " not in lines
          and f"\n{major}.{minor}  2027-04-30" in lines,
          f"a minor of the new major keeps the previous major's end date: {lines}")

    # examples of a candidate in the pinned docs stay as written through the releases after it
    tmp = copy()
    example = (f"\n`{nxt}-rc.1`, slonbase_{nxt}-rc.1_amd64.deb, slonbase-{nxt}-rc.1-1.x86_64.rpm, "
               f":{nxt}-rc.1, SLONBASE_VERSION={nxt}-rc.1, /v{nxt}-rc.1/\n")
    (tmp / "docs/installation.md").write_text(read(tmp, "docs/installation.md") + example)
    run(tmp, nxt)
    log = read(tmp, "CHANGELOG.md")
    (tmp / "CHANGELOG.md").write_text(log.replace("## [Unreleased]\n", "## [Unreleased]\n\n### Fixed\n\n- A fix.\n", 1))
    run(tmp, f"{major}.{minor + 1}.1", date="2027-02-01")
    check(read(tmp, "docs/installation.md").endswith(example),
          "the pins of later releases leave a candidate's examples alone: "
          + read(tmp, "docs/installation.md")[-len(example):])
    check(f"{major}.{minor + 1}.1" in read(tmp, "docs/installation.md"), "the later release moves the pins")

    # a release without candidates, as before
    tmp = copy()
    run(tmp, nxt)
    log = read(tmp, "CHANGELOG.md")
    check(section(log, nxt) == unreleased and section(log, "Unreleased") == "", "a plain release")
    check(nxt in read(tmp, "docs/installation.md"), "a plain release moves the pins")

    # what is refused
    tmp = copy()
    run(tmp, f"{base}-rc.1", ok=False)       # older than what Cargo.toml says
    run(tmp, f"{nxt}-beta.1", ok=False)      # only -rc.N
    run(tmp, f"{nxt}-rc.0", ok=False)
    run(tmp, f"{nxt}-rc.1")
    run(tmp, f"{nxt}-rc.1", ok=False)        # no older than the candidate it is at

    if failures:
        sys.exit(f"{len(failures)} check(s) failed")
    print("prepare-release: candidates and releases as expected")


if __name__ == "__main__":
    main()
