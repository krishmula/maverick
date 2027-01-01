#!/usr/bin/env python3
"""Fills the same live forms with the released version and with this one, and names every
answer that used to go in at the first try and no longer does. Nothing is ever submitted.

    scripts/compare/compare.py              compare this commit with the latest release
    scripts/compare/compare.py --record     and tell GitHub, which a release needs
    --old v1.5.0          compare with another version
    --new v1.5.0          judge a released version instead of this commit
    --postings FILE       use these postings, one address per line, instead of recent ones
    --accept "School"     let one question change, for a change made on purpose

The applicant is made up. A stand-in answers for the model (see stand_in.py), so the same form gives
the same result each time. Whether a real model picks the right answer is not tested here.
"""

import argparse
import json
import os
import re
import shlex
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import urllib.parse
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
CACHE = Path.home() / ".cache" / "maverick-compare"
DATABASE = Path.home() / "Library/Application Support/dev.maverick.app/maverick.db"
STATUS = "old and new version compared"
TEST = "a_list_of_live_postings"
EACH = 5  # postings of each system
ENOUGH = {"Greenhouse": 3, "Ashby": 2, "Lever": 1}  # open forms of each system
MUST_ASK = {"Greenhouse": ["School", "Degree", "Discipline"]}
HOSTS = {"greenhouse.io": "Greenhouse", "ashbyhq.com": "Ashby", "lever.co": "Lever"}
PDF = (
    b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n"
    b"2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n"
    b"3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n"
)


def fields_of(line):
    """Each question of one filled form, by title and its place among equal titles, with whether an
    answer went in at the first try, and what happened when it did not."""
    failed = dict(line.get("first_try_failures", []))
    seen, fields = Counter(), {}
    for field in line.get("fields", []):
        # Versions before 1.5.0 cut a title at 160 characters.
        title = " ".join(field["title"][:150].split())
        seen[title] += 1
        first = field["result"] == "filled" and field["title"] not in failed
        why = failed.get(field["title"]) or f"{field['result']}: {field['said']}"
        fields[(title, seen[title])] = (first, field["result"] == "failed" or field["title"] in failed, why)
    return fields


def regressions(old, new, accepted=()):
    """What one form lost between two fills, as {question: why}."""
    if "fields" not in old:
        return {}
    if "fields" not in new:
        return {"the whole form": new.get("error") or ("said to be closed" if new.get("closed") else "not filled")}
    before, after = fields_of(old), fields_of(new)
    lost = {}
    for key, (first, _, _) in before.items():
        if first and key not in after:
            lost[key[0]] = "no longer listed"
        elif first and not after[key][0]:
            lost[key[0]] = after[key][2]
    for key, (_, failed, why) in after.items():
        if failed and not before.get(key, (False, False, ""))[1]:
            lost.setdefault(key[0], why)
    return {title: why for title, why in lost.items() if title not in accepted}


def uncovered(lines):
    """What the compared forms did not exercise, so that a pass means something."""
    forms = [line for line in lines if "fields" in line]
    missing = []
    for system, enough in ENOUGH.items():
        found = [line for line in forms if line["system"] == system]
        if len(found) < enough:
            missing.append(f"{len(found)} open {system} forms, needs {enough}")
        titles = {title for line in found for (title, _), (first, _, _) in fields_of(line).items() if first}
        missing += [f"no {system} form took {title}" for title in MUST_ASK.get(system, []) if title not in titles]
    return missing


def system_of(address):
    host = urllib.parse.urlsplit(address).hostname or ""
    return next((name for end, name in HOSTS.items() if host == end or host.endswith("." + end)), None)


def recent_postings():
    """The newest postings the app found, a few for each system and one for each company."""
    with tempfile.TemporaryDirectory() as folder:
        for file in DATABASE.parent.glob("maverick.db*"):
            if file.name in ("maverick.db", "maverick.db-wal"):
                shutil.copy(file, folder)
        db = sqlite3.connect(Path(folder) / "maverick.db")
        rows = db.execute("SELECT coalesce(address, link), company FROM postings ORDER BY found_at DESC").fetchall()
        db.close()
    waiting = {name: {} for name in ENOUGH}
    for address, company in rows:
        system = system_of(address)
        if system and company not in waiting[system] and len(waiting[system]) < 6 * EACH:
            waiting[system][company] = address
    chosen = []
    for system, found in waiting.items():
        still_open = [address for address in found.values() if is_open(system, address)]
        # The forms that ask for a degree come first.
        still_open.sort(key=lambda address: not asks_education(system, address))
        chosen += still_open[:EACH]
    return chosen


def fetched(address):
    asked = subprocess.run(["curl", "-sL", "-m", "10", "-w", "\n%{http_code}", address], capture_output=True, text=True)
    body, _, status = asked.stdout.rpartition("\n")
    return status, body


def greenhouse_data(address):
    found = re.search(r"greenhouse\.io/([^/?]+)/jobs/(\d+)", address)
    if not found:
        return "404", ""
    return fetched(f"https://boards-api.greenhouse.io/v1/boards/{found[1]}/jobs/{found[2]}?questions=true")


def is_open(system, address):
    status, _ = greenhouse_data(address) if system == "Greenhouse" else fetched(address)
    return status == "200"


def asks_education(system, address):
    return system == "Greenhouse" and '"education":"education_' in greenhouse_data(address)[1].replace(" ", "")


def built(source, target):
    """Builds one version's Chrome tests and gives the test binary."""
    env = {**os.environ, "CARGO_TARGET_DIR": str(target), "CARGO_BUILD_JOBS": str(max(2, os.cpu_count() // 2))}
    command = ["cargo", "test", "--locked", "-p", "maverick", "--test", "chrome", "--no-run", "--message-format=json"]
    made = subprocess.run(command, cwd=source, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if made.returncode:
        sys.exit(f"{source} did not build:\n{made.stderr[-3000:]}")
    messages = [json.loads(line) for line in made.stdout.splitlines() if line.startswith("{")]
    return next(one["executable"] for one in messages if one.get("executable") and one["target"]["name"] == "chrome")


def chrome(folder):
    named = os.environ.get("MAVERICK_E2E_CHROME")
    cache = Path.home() / ".cache/puppeteer/chrome"
    binary = "Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"
    number = lambda path: [int(part) for part in re.findall(r"\d+", path.parts[path.parts.index("chrome") + 1])]
    found = named or max(cache.glob(f"*/*/{binary}"), key=number, default=None)
    if not found:
        sys.exit("no Chrome for Testing: npx @puppeteer/browsers install chrome@stable --path ~/.cache/puppeteer")
    # An older version starts Chrome without this, and the empty home has no keychain.
    script = folder / "chrome"
    script.write_text(f'#!/bin/bash\nexec "{found}" --use-mock-keychain "$@"\n')
    script.chmod(0o755)
    return script


class Fills:
    """Fills lists of postings with either version, from a home without settings, with a stand-in for the model."""

    def __init__(self, folder, binaries):
        self.folder, self.binaries, self.runs = folder, binaries, 0
        self.broken = None
        self.lock = threading.Lock()
        self.chrome = chrome(folder)
        resume = folder / "Ada-Example-Resume.pdf"
        resume.write_bytes(PDF)
        applicant = json.loads((HERE / "applicant.json").read_text())
        self.answers = folder / "answers.json"
        self.answers.write_text(json.dumps({**applicant, "resume": str(resume)}))

    def fill(self, version, postings, at_once):
        if not postings:
            return {}
        with self.lock:
            self.runs += 1
            run = self.folder / f"{self.runs}-{version}"
        home = run / "home"
        # Maverick looks in this folder first, so no real model is reached.
        claude = home / ".local/bin/claude"
        claude.parent.mkdir(parents=True)
        claude.write_text(f'#!/bin/bash\nexec {shlex.join([sys.executable, str(HERE / "stand_in.py")])}\n')
        claude.chmod(0o755)
        (run / "postings.txt").write_text("\n".join(postings))
        binary, source = self.binaries[version]
        # Built from nothing, so that no variable that submits or uses the real browser gets in.
        env = {
            "HOME": str(home),
            "PATH": "/usr/bin:/bin",
            "TMPDIR": tempfile.gettempdir(),
            "MAVERICK_E2E_CHROME": str(self.chrome),
            "MAVERICK_E2E_SURVEY": str(run / "postings.txt"),
            "MAVERICK_E2E_SURVEY_OUT": str(run / "out.jsonl"),
            "MAVERICK_E2E_SURVEY_ANSWERS": str(self.answers),
            "MAVERICK_E2E_SURVEY_AT_ONCE": str(at_once),
        }
        with open(run / "log.txt", "w") as log:
            subprocess.run(
                [binary, "--ignored", "--nocapture", TEST], cwd=source / "app", env=env, stdout=log, stderr=log
            )
        out = run / "out.jsonl"
        lines = [json.loads(line) for line in out.read_text().splitlines()] if out.exists() else []
        if not lines:
            self.broken = f"the {version} version could not fill anything, which says nothing about it: {run}/log.txt"
        if any("sent" in line for line in lines):
            self.broken = f"a form was sent, which must never happen: {out}"
        if problem := next((line["model_problem"] for line in lines if line.get("model_problem")), None):
            self.broken = f"the stand-in for the model failed with the {version} version: {problem}"
        return {line["posting"]: line for line in lines}

    def both(self, postings):
        """Fills every posting once with each version. Ashby takes one form at a time."""
        ashby = [one for one in postings if system_of(one) == "Ashby"]
        rest = [one for one in postings if system_of(one) != "Ashby"]
        results = {"old": {}, "new": {}}

        def work(steps):
            for version, some, at_once in steps:
                results[version].update(self.fill(version, some, at_once))

        plans = [[("old", ashby, 1), ("new", ashby, 1)], [("old", rest, 2)], [("new", rest, 2)]]
        threads = [threading.Thread(target=work, args=(plan,)) for plan in plans]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        if self.broken:
            sys.exit(self.broken)
        nothing = {"error": "the fill ended without a result"}
        return {one: (results["old"].get(one, nothing), results["new"].get(one, nothing)) for one in postings}


def checked_out(version):
    source = CACHE / version
    if not source.exists():
        git("worktree", "prune")
        git("worktree", "add", "--detach", str(source), version)
    return source


def git(*arguments):
    return subprocess.run(["git", *arguments], cwd=ROOT, check=True, capture_output=True, text=True).stdout.strip()


def main():
    parse = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parse.add_argument("--old")
    parse.add_argument("--new")
    parse.add_argument("--postings", type=Path)
    parse.add_argument("--accept", action="append", default=[], metavar="QUESTION")
    parse.add_argument("--record", action="store_true")
    asked = parse.parse_args()

    commit = git("rev-parse", f"{asked.new or 'HEAD'}^{{commit}}")
    if asked.record and (asked.new or git("status", "--porcelain")):
        sys.exit("commit your changes first: the result is recorded for one exact commit")
    old = asked.old or git("tag", "--list", "v*", "--sort=-v:refname").splitlines()[0]
    versions = {"old": checked_out(old), "new": checked_out(asked.new) if asked.new else ROOT}
    targets = {"old": f"target-{old}", "new": f"target-{asked.new or 'new'}"}
    # A build folder takes gigabytes, so the ones for other versions go.
    for left in CACHE.glob("target-*"):
        if left.name not in [*targets.values(), "target-new"]:
            shutil.rmtree(left)

    print(f"comparing {old} with {asked.new or commit[:9]}", flush=True)
    binaries = {}
    builders = [
        threading.Thread(
            target=lambda name=name, at=at: binaries.update({name: (built(at, CACHE / targets[name]), at)})
        )
        for name, at in versions.items()
    ]
    for builder in builders:
        builder.start()
    postings = asked.postings.read_text().split() if asked.postings else recent_postings()
    for builder in builders:
        builder.join()
    if len(binaries) != 2:
        sys.exit("a version did not build")

    folder = Path(tempfile.mkdtemp(prefix="maverick-compare-"))
    if not postings:
        sys.exit("found no open postings. Name some with --postings")
    print(f"filling {len(postings)} forms with each version, details in {folder}", flush=True)
    fills = Fills(folder, binaries)
    results = fills.both(postings)
    lost = {one: found for one, pair in results.items() if (found := regressions(*pair, asked.accept))}

    # A slow site can fail once. What fails again with the new version and not with the old one counts.
    confirmed, once = {}, {}
    if lost:
        print(f"filling {len(lost)} forms again to be sure", flush=True)
        for one, pair in fills.both(list(lost)).items():
            again = regressions(*pair, asked.accept)
            for title, why in lost[one].items():
                (confirmed if title in again else once).setdefault(one, {})[title] = why

    for heading, found in [("WORSE THAN BEFORE", confirmed), ("Failed once, then went in. Look at these", once)]:
        for one, titles in found.items():
            print(f"\n{heading}: {one}")
            for title, why in titles.items():
                print(f"  {title[:100]}: {why[:300]}")
    missing = uncovered([new_line for _, new_line in results.values()])
    for one in missing:
        print(f"\nNOT ENOUGH TO JUDGE: {one}")
    forms = sum("fields" in old_line and "fields" in new_line for old_line, new_line in results.values())
    answers = sum(first for _, new_line in results.values() for first, _, _ in fields_of(new_line).values())
    passed = not confirmed and not missing
    said = f"{forms} forms against {old}, {answers} answers in at the first try"
    if confirmed:
        said = f"{sum(map(len, confirmed.values()))} answers worse than in {old}"
    elif missing:
        said = f"not enough open forms to judge against {old}"
    if asked.accept:
        said += f", {len(asked.accept)} accepted"
    print(f"\n{'PASSED' if passed else 'FAILED'}: {said}")
    if asked.record:
        state = "success" if passed else "failure"
        sent = ["gh", "api", f"repos/{{owner}}/{{repo}}/statuses/{commit}", "-f", f"state={state}"]
        subprocess.run([*sent, "-f", f"context={STATUS}", "-f", f"description={said[:140]}"], cwd=ROOT, check=True, stdout=subprocess.DEVNULL)
        print(f"recorded on GitHub for {commit[:9]}")
    sys.exit(0 if passed else 1)


if __name__ == "__main__":
    main()
