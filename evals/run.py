#!/usr/bin/env python3
"""Release evals for Mutie. README.md explains the questions and the release bar.

  pick    choose and pin the public sample (network only; never runs Mutie)
  start   does an unmodified project get through init, list and check?
  replay  run real commits with --since, then check selections and answers independently
  review  print a sheet of missed mutations for a person to rate
  rate    show the unrated ones and save each answer
  score   compare saved results with the release bar
"""
import argparse
import hashlib
import json
import os
import pathlib
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent
MUTIE = os.environ.get("MUTIE", "mutie")

# The public sampling rule. Fixed before seeing any result, so projects can't be
# picked because they happen to work. About a third fail their own tests in a
# container, and only the rest count.
SAMPLE = 30
QUERY = "stars:300..3000 pushed:>2026-09-01 size:<20000 archived:false"
SEARCH = {"rust": "rust", "go": "go", "python": "python", "js": "typescript"}
MANIFEST = {"rust": "Cargo.toml", "go": "go.mod", "python": "pyproject.toml", "js": "package.json"}

HISTORY = 20  # recent commits inspected per project
RUNS = 2  # commits replayed per project
TRIES = 8  # commits considered for those replays; ones failing their own tests are skipped
LARGEST = 30  # skip replaying commits with more mutations than this, or fewer in slow projects
BUDGET = 1200  # seconds of the project's own test time to spend on one replayed commit
CHECKED = 10  # mutations independently checked per replayed commit
RUN_LIMIT = 3600  # seconds before a Mutie run counts as hung, and so as failed


# --- helpers ---------------------------------------------------------------

def run(args, cwd, timeout=900, env=None):
    """Run a command in its own process group; never raises for its failure."""
    started = time.monotonic()
    with tempfile.TemporaryFile() as out:
        child = subprocess.Popen(args, cwd=cwd, env={**os.environ, **(env or {})}, stdin=subprocess.DEVNULL,
                                 stdout=out, stderr=subprocess.STDOUT, start_new_session=True)
        try:
            code = child.wait(timeout)
        except subprocess.TimeoutExpired:
            code = None
        try:  # also removes background children the command left behind
            os.killpg(child.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
        child.wait()
        out.seek(0)
        text = out.read().decode(errors="replace")
    return {"code": code, "seconds": round(time.monotonic() - started, 2), "text": text}


def git(root, *args):
    done = subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True)
    return done.stdout.decode(errors="replace")  # diffs can contain binary files


def tail(text, lines=6):
    text = re.sub(r"\x1b\[[0-9;]*m", "", text)
    return "\n".join(line[:300] for line in text.strip().splitlines()[-lines:])


def checkout(project, work, name="project"):
    root = work / project["lang"] / project["name"].replace("/", "__") / name
    if not root.exists():
        root.parent.mkdir(parents=True, exist_ok=True)
        depth = [] if "path" in project else ["--depth", "100"]
        source = project.get("path") or project["url"]
        subprocess.run(["git", "clone", "-q", "--no-hardlinks", *depth, source, str(root)], check=True)
    git(root, "checkout", "-q", "--force", project["commit"])
    return root


def npm(root):
    for lock, tool in (("pnpm-lock.yaml", "pnpm"), ("yarn.lock", "yarn"), ("bun.lock", "bun"), ("bun.lockb", "bun")):
        if (root / lock).exists():
            return tool
    return "npm"


def prepare(root, lang):
    """Install dependencies the way a contributor would. Mutie never does this itself."""
    if lang in ("js", "python"):
        git(root, "clean", "-ffdxq")  # this is always our clone; packages belong to one commit
    if lang == "js":
        return run([npm(root), "install"], root)
    if lang == "python":
        steps = ["uv venv -q --python 3.14.7 .venv",
                 "(uv pip install -q -e '.[dev,test,tests]' || uv pip install -q -e .)",
                 "for g in dev test tests; do uv pip install -q --group $g 2>/dev/null; done",
                 "uv pip install -q pytest==9.0.2"]
        return run(["sh", "-c", f"{steps[0]} && {steps[1]}; {steps[2]}; {steps[3]}"], root)
    return None


def native(root, lang):
    """The project's own test command."""
    if lang == "rust":
        workspace = re.search(r"^\[workspace", (root / "Cargo.toml").read_text(), re.M)
        return ["cargo", "test", "--locked", "--tests", *(["--workspace"] if workspace else [])]
    if lang == "go":
        return ["go", "test", "-count=1", "./..."]
    if lang == "python":
        return [str(root / ".venv/bin/python"), "-m", "pytest", "-q"]
    return ["env", "CI=1", npm(root), "run", "test"]  # CI stops runners from waiting in watch mode


def suite(root, lang):
    """The tests Mutie documents running: for JS/TS, Vitest without linting or type checks."""
    if lang != "js":
        return native(root, lang)
    scripts = json.loads((root / "package.json").read_text()).get("scripts", {})
    names = sorted(scripts, key=lambda name: (name != "test", not name.startswith("test"), name))
    found = (re.search(r"(?:^|&& *)((?:\w+=\S+ +)*vitest\b(?! +bench)[^&|;]*)", scripts[name]) for name in names)
    command = next((match.group(1) for match in found if match), "vitest run")
    return ["env", "CI=1", f"PATH={root / 'node_modules/.bin'}:{os.environ['PATH']}", "sh", "-c", command]


def tree(root):
    """Digest of everything the user would notice changing, except Mutie's own files."""
    files = git(root, "ls-files", "-z", "--cached", "--others", "--exclude-standard").split("\0")
    digest = {}
    for name in sorted(set(files)):
        path = root / name
        if name and not name.startswith(".mutie/") and name != "mutie.toml" and path.is_file():
            digest[name] = hashlib.sha256(path.read_bytes()).hexdigest() + oct(path.stat().st_mode)
    ignored = git(root, "status", "--porcelain", "--ignored").splitlines()
    digest["ignored"] = sorted(line for line in ignored if ".mutie" not in line and "mutie.toml" not in line)
    digest["head"] = git(root, "rev-parse", "HEAD")
    return digest


def save(out, name, value):
    out.mkdir(parents=True, exist_ok=True)
    (out / f"{name}.json").write_text(json.dumps(value, indent=1) + "\n")


# --- pick ------------------------------------------------------------------

def contains(root, pattern, regex):
    return any(re.search(regex, path.read_text(errors="ignore")) for path in root.rglob(pattern)
               if path.is_file() and ".git" not in path.parts)


def ineligible(root, lang):
    """Why a project is outside the sample: only missing a manifest, tests or a required runner."""
    if not (root / MANIFEST[lang]).is_file():
        return f"no root {MANIFEST[lang]}"
    if lang == "rust":
        return None if contains(root, "*.rs", r"#\[(tokio::)?test\]") else "no tests"
    if lang == "go":
        return None if contains(root, "*_test.go", r"func Test") else "no tests"
    if lang == "python":
        pytest = "pytest" in (root / "pyproject.toml").read_text()
        return None if pytest and contains(root, "*test*.py", r"def test") else "no pytest suite"
    return None if "vitest" in (root / "package.json").read_text() else "doesn't use Vitest"


def search(language):
    for page in (1, 2, 3):
        query = urllib.parse.urlencode({"q": f"language:{language} {QUERY}", "sort": "stars",
                                        "per_page": 100, "page": page})
        with urllib.request.urlopen(f"https://api.github.com/search/repositories?{query}") as reply:
            yield from json.load(reply)["items"]


def pick(args):
    previous = json.loads(args.projects.read_text()) if args.projects.exists() else {"projects": []}
    used = sorted({*previous.get("used", []), *(project["name"] for project in previous["projects"])})
    sample, skipped = [], []
    for lang, language in SEARCH.items():
        kept = 0
        for item in search(language):
            if kept == SAMPLE:
                break
            if item["full_name"] in used:  # it already guided development
                continue
            entry = {"name": item["full_name"], "lang": lang}
            root = args.work / "pick" / lang / item["full_name"].replace("/", "__")
            if not root.exists():
                done = run(["git", "clone", "-q", "--depth", "1", item["clone_url"], str(root)], args.work)
                if done["code"] != 0:
                    skipped.append({**entry, "why": "clone failed"})
                    continue
            why = ineligible(root, lang)
            if why:
                skipped.append({**entry, "why": why})
                continue
            sample.append({**entry, "url": item["clone_url"], "commit": git(root, "rev-parse", "HEAD").strip()})
            kept += 1
        print(f"{lang}: {kept} projects", file=sys.stderr, flush=True)
    shutil.rmtree(args.work / "pick")
    print(json.dumps({"query": QUERY, "used": used, "projects": sample, "skipped": skipped}, indent=1))


# --- start -----------------------------------------------------------------

def start(args, project):
    root, lang = checkout(project, args.work), project["lang"]
    result = {"name": project["name"], "lang": lang, "set": args.set}
    setup = prepare(root, lang)
    if setup and setup["code"] != 0:
        result["setup"] = tail(setup["text"])
    own = run(native(root, lang), root)
    result["native"] = {"passed": own["code"] == 0, "seconds": own["seconds"], "tail": tail(own["text"])}
    (root / "mutie.toml").unlink(missing_ok=True)  # left by an earlier start
    before = tree(root)
    flags = ["--lang", lang]
    if lang == "python":
        flags += ["--python", str(root / ".venv/bin/python")]
    steps = [("init", ["init", "--non-interactive"]), ("list", ["list", "--json"]), ("check", ["check"])]
    for stage, command in steps:
        done = run([MUTIE, *command], root)
        if stage == "init" and done["code"] != 0:  # allow naming the language; count it separately
            result["init_needed_flags"] = tail(done["text"], 3)
            done = run([MUTIE, *command, *flags], root)
        if stage == "list" and done["code"] == 0:
            result["mutations"] = len(listed(root)[0])
        if done["code"] != 0:
            result.update(stopped_at=stage, message=tail(done["text"]))
            break
        result[f"{stage}_seconds"] = done["seconds"]
    result["started"] = "stopped_at" not in result
    result["tree_unchanged"] = tree(root) == before
    shutil.rmtree(root / "target", ignore_errors=True)  # Rust builds are large
    return result


# --- replay ----------------------------------------------------------------

def mutate(args, root, command, interrupt=False):
    """Run Mutie with a private temporary directory, so anything left behind is visible."""
    scratch = pathlib.Path(tempfile.mkdtemp(prefix="evals-", dir=args.work))
    before, started = tree(root), time.monotonic()
    events, signalled = [], None
    with open(scratch.with_suffix(".err"), "w+") as errors:
        child = subprocess.Popen([MUTIE, *command, "--json"], cwd=root, stdout=subprocess.PIPE, stderr=errors,
                                 env={**os.environ, "TMPDIR": str(scratch)}, text=True, start_new_session=True)
        hung = threading.Timer(RUN_LIMIT, os.killpg, (child.pid, signal.SIGKILL))
        hung.start()
        for line in child.stdout:
            events.append({**json.loads(line), "at": round(time.monotonic() - started, 2)})
            if interrupt and signalled is None and events[-1]["event"] == "mutation_started":
                signalled = time.monotonic()
                child.send_signal(signal.SIGINT)
        child.stdout.close()
        code = child.wait()
        hung.cancel()
        ended = time.monotonic()
        errors.seek(0)
        message = tail(errors.read())
    processes = subprocess.run(["ps", "-axo", "pid=,command="], capture_output=True, text=True).stdout
    mess = {"files_changed": tree(root) != before,
            "temporary": sorted(path.name for path in scratch.iterdir()),
            "processes": [line.strip()[:200] for line in processes.splitlines() if str(scratch) in line]}
    shutil.rmtree(scratch, ignore_errors=True)
    scratch.with_suffix(".err").unlink()
    of = lambda kind: [event for event in events if event["event"] == kind]
    mutations = {event["id"]: event for event in of("mutation")}
    for event in of("mutation_finished"):
        mutations[event["id"]].update(outcome=event["outcome"], seconds=event["duration_seconds"], error=event["error"])
    result = {"exit": code, "seconds": round(ended - started, 2), "message": message, "mess": mess,
              "first_answer": next((event["at"] for event in of("mutation_finished")), None),
              "baseline": next((event["at"] for event in of("plan")), None),
              "report": next((event["report"] for event in of("run_started")), None),
              "summary": next(iter(of("summary")), None), "mutations": list(mutations.values())}
    if interrupt:
        result["stopped_after"] = round(ended - signalled, 2) if signalled else None
    return result


def referee(root, lang, mutation, limit):
    """Decide an outcome without Mutie: edit the file, run the project's own tests."""
    path = root / mutation["file"]
    original = path.read_bytes()
    span = slice(mutation["byte_start"], mutation["byte_end"])
    if original[span] != mutation["original"].encode():
        raise RuntimeError(f"{mutation['file']} does not match the reported original text")
    path.write_bytes(original[:span.start] + mutation["replacement"].encode() + original[span.stop:])
    try:
        command = suite(root, lang)
        if lang == "rust" and run([*command, "--no-run"], root)["code"] != 0:
            return "build_failed"
        done = run(command, root, timeout=limit)
        if done["code"] is None:
            return "timeout"
        if lang == "go" and re.search(r"\[(build|setup) failed\]", done["text"]):
            return "build_failed"
        return "missed" if done["code"] == 0 else "killed"
    finally:
        path.write_bytes(original)


def verdict(reported, votes):
    """agree, wrong, flaky (the project's tests disagree with themselves) or no_answer."""
    if len(set(votes)) > 1:
        return "flaky"
    if reported == votes[0]:
        return "agree"
    return "no_answer" if reported in (None, "error", "timeout") else "wrong"


def judge(root, lang, mutation, limit):
    votes = [referee(root, lang, mutation, limit)]
    if verdict(mutation.get("outcome"), votes) != "agree":
        votes += [referee(root, lang, mutation, limit) for _ in range(2)]
    return {"mutation": mutation["id"], "reported": mutation.get("outcome"), "referee": votes,
            "verdict": verdict(mutation.get("outcome"), votes)}


def listed(root, *flags):
    """The mutations `mutie list` selects, or None with its message."""
    done = run([MUTIE, "list", "--json", *flags], root)
    found = re.search(r"^\{.*", done["text"], re.M | re.S) if done["code"] == 0 else None
    return (json.loads(found.group())["mutations"], None) if found else (None, tail(done["text"], 3))


def changed(root, parent, commit, names):
    """Lines a person would call changed: new according to blame, or beside removed code."""
    lines = {}
    for name in names:
        blame = git(root, "blame", "-s", f"{parent}..{commit}", "--", name).split("\n")
        lines[name] = {n for n, line in enumerate(blame, 1) if line and not line.startswith("^")}
    name = None
    for part in re.split(r"^(?=diff --git |@@ )", git(root, "-c", "core.quotePath=false", "diff", "-M", "--text",
                                                        "--unified=0", parent, commit), flags=re.M):
        if part.startswith("diff "):
            found = re.search(r"^\+\+\+ b/(.*?)\t?$", part, re.M)
            name = found and found.group(1)
        elif name in lines and (hunk := re.match(r"@@ -\S+ \+(\d+),0 @@", part)):
            if any(line[1:].strip() for line in part.split("\n")[1:] if line.startswith("-")):
                lines[name] |= {int(hunk.group(1)), int(hunk.group(1)) + 1}
    return lines


def selection(root, parent, commit, selected):
    """Compare what --since selected with the full list narrowed by `changed`."""
    everything, message = listed(root)
    if everything is None:
        return {"message": message}
    key = lambda m: (m["file"], m["byte_start"], m["byte_end"], m["operator"], m["replacement"])
    lines = changed(root, parent, commit, {m["file"] for m in everything})
    expected = {key(m) for m in everything
                if any(n in lines[m["file"]] for n in range(m["line"], m["line"] + m["original"].count("\n") + 1))}
    selected = {key(m) for m in selected}
    return {"expected": len(expected), "skipped": sorted(expected - selected)[:10],
            "unexpected": sorted(selected - expected)[:10]}


def excerpt(root, mutation):
    lines = (root / mutation["file"]).read_text(errors="replace").splitlines()
    first = max(0, mutation["line"] - 9)
    return "\n".join(f"{n + 1:5} {lines[n]}" for n in range(first, min(len(lines), mutation["line"] + 8)))


def largest(native_seconds):
    """Speed is estimated for every commit, so slow projects can replay smaller ones."""
    return max(3, min(LARGEST, int(BUDGET / max(native_seconds, 1))))


def replay(args, project, native_seconds):
    root, lang = checkout(project, args.work), project["lang"]
    result = {"name": project["name"], "lang": lang, "set": args.set, "history": [], "runs": [], "skipped": []}
    commits = git(root, "rev-list", "--first-parent", f"--max-count={HISTORY + 1}", project["commit"]).split()
    parent_of = dict(zip(commits, commits[1:]))
    for commit, parent in zip(commits, commits[1:]):
        git(root, "checkout", "-q", "--force", commit)
        found, message = listed(root, "--since", parent)
        entry = {"commit": commit, "parent": parent, "mutations": None if found is None else len(found)}
        entry.update({"message": message} if found is None else
                     {"selection": selection(root, parent, commit, found)})
        result["history"].append(entry)
    usable = [entry for entry in result["history"] if entry["mutations"]
              and entry["mutations"] <= largest(native_seconds)]
    for entry in usable[:TRIES]:
        if len(result["runs"]) == RUNS:
            break
        commit, parent = entry["commit"], entry["parent"]
        # The referee has its own checkout and build directory; nothing is shared with Mutie.
        # It goes first: a commit failing its own tests says nothing about Mutie.
        court = checkout({**project, "commit": commit}, args.work, "referee")
        prepare(court, lang)
        own = run(suite(court, lang), court)
        if own["code"] != 0:
            result["skipped"].append({"commit": commit, "message": tail(own["text"])})
            continue
        git(root, "checkout", "-q", "--force", commit)
        prepare(root, lang)
        outcome = mutate(args, root, ["run", "--since", parent])
        outcome.update(commit=commit, checks=[], repeats=[], referee_seconds=own["seconds"])
        result["runs"].append(outcome)
        for mutation in outcome["mutations"]:
            if mutation.get("outcome") == "missed":
                mutation["excerpt"] = excerpt(root, mutation)
        finished = [m for m in outcome["mutations"] if "outcome" in m]
        chosen = random.Random(commit).sample(finished, min(CHECKED, len(finished)))
        if not chosen:
            continue
        limit = max(60, own["seconds"] * 5)
        outcome["checks"] = [judge(court, lang, mutation, limit) for mutation in chosen]
        again = mutate(args, root, ["rerun", outcome["report"], "--id", ",".join(str(m["id"]) for m in chosen)])
        first = {m["id"]: m["outcome"] for m in chosen}
        outcome["repeats"] = [{"mutation": m["source_id"], "first": first[m["source_id"]], "again": m.get("outcome")}
                              for m in again["mutations"]]
        outcome["repeat_mess"] = again["mess"]
    if result["runs"]:  # the last replayed commit is still checked out, with its packages
        stopped = mutate(args, root, ["run", "--since", parent_of[result["runs"][-1]["commit"]]], interrupt=True)
        result["cancelled"] = {key: stopped[key] for key in ("exit", "stopped_after", "mess", "summary", "message")}
    shutil.rmtree(root.parent)  # both checkouts; saved results hold everything needed
    return result


# --- command line ----------------------------------------------------------

def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("stage", choices=["pick", "start", "replay", "review", "rate", "score"])
    parser.add_argument("--projects", type=pathlib.Path, default=HERE / "public.json")
    parser.add_argument("--set", default="public", help="name recorded with the results")
    parser.add_argument("--work", type=pathlib.Path, default=pathlib.Path("/work"))
    parser.add_argument("--out", type=pathlib.Path, default=pathlib.Path("/out"))
    parser.add_argument("--lang", choices=list(MANIFEST))
    parser.add_argument("--only", help="run one project by name")
    args = parser.parse_args()
    args.work, args.out = args.work.resolve(), args.out.resolve()
    if args.stage == "pick":
        return pick(args)
    if args.stage in ("review", "rate", "score"):
        import score
        return {"review": score.review, "rate": score.rate, "score": score.main}[args.stage](args.out)
    for project in json.loads(args.projects.read_text())["projects"]:
        if args.lang not in (None, project["lang"]) or args.only not in (None, project["name"]):
            continue
        name = f"{args.stage}-{args.set}-{project['lang']}-{project['name'].replace('/', '__')}"
        if (args.out / f"{name}.json").exists():
            continue
        if args.stage == "replay":
            began = args.out / f"{name.replace('replay', 'start', 1)}.json"
            began = json.loads(began.read_text()) if began.exists() else {}
            if not began.get("started"):
                continue
        print(f"{time.strftime('%H:%M:%S')} {name}", flush=True)
        try:
            if args.stage == "start":
                value = start(args, project)
            else:
                value = replay(args, project, began["native"]["seconds"])
        except Exception as error:  # a broken eval is reported, never counted as a pass
            value = {"name": project["name"], "lang": project["lang"], "set": args.set, "broken": repr(error)}
            print(f"  eval broke: {error!r}", flush=True)
        save(args.out, name, value)


if __name__ == "__main__":
    main()
