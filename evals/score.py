"""Compare saved eval results with the release bar in README.md."""
import collections
import json
import random
import statistics

REQUIRED = ["rust", "go", "js"]  # the release waits for these
EXPERIMENTAL = ["python"]  # reported, but never holds up the release

# The release bar. Change these only as a deliberate decision, not to fit a result.
START_SHARE, START_PROJECTS = 0.80, 15
COMPLETE_COMMITS = 20
CHECKED_ANSWERS, EACH_OUTCOME, NO_ANSWER_SHARE = 100, 30, 0.05
FAST_SECONDS, SLOW_SECONDS, TIMED_COMMITS = 300, 900, 20
USEFUL_SHARE, REVIEWED = 0.60, 20  # the share applies to all required languages together
STOP_SECONDS, SAFE_RUNS = 10, 10

REVIEW_PER_PROJECT = 4
RATINGS = {"gap": "I'd add or strengthen a test for this",
           "noise": "a real change, but not worth a test",
           "same": "the program behaves the same either way"}


def load(out):
    return [json.loads(path.read_text()) for path in sorted(out.rglob("*.json"))
            if path.name.startswith(("start-", "replay-"))], \
        [json.loads(path.read_text()) for path in sorted(out.rglob("review*.json"))]


def status(measured, needed, passed):
    """Too little evidence is never a pass, but a failure already seen is a failure."""
    if not passed and measured:
        return "FAIL"
    return "PASS" if measured >= needed else "NOT ENOUGH DATA"


def starts(results):
    # Only the public sample counts: private projects guided development.
    rows = [r for r in results if "native" in r and r["set"] == "public"]
    healthy = [r for r in rows if r["native"]["passed"]]
    good = [r for r in healthy if r["started"]]
    share = len(good) / len(healthy) if healthy else 0
    text = f"{len(good)} of {len(healthy)} projects ({len(rows) - len(healthy)} more fail their own tests here)"
    # A shortfall counts once the missing projects couldn't rescue it.
    possible = (len(good) + max(0, START_PROJECTS - len(healthy))) / max(START_PROJECTS, len(healthy))
    return status(len(healthy), START_PROJECTS, share >= START_SHARE or possible >= START_SHARE), text


def replays(results):
    return [(r, run) for r in results for run in r.get("runs", [])]


def right(results):
    checks = [check for _, run in replays(results) for check in run["checks"]]
    found = collections.Counter(check["verdict"] for check in checks)
    agreed = collections.Counter(check["reported"] for check in checks if check["verdict"] == "agree")
    answered = found["agree"] + found["wrong"] + found["no_answer"]
    failed = sum(1 for _, run in replays(results) if run["exit"] not in (0, 3))
    skipped = sum(len(r.get("skipped", [])) for r in results)
    text = f"{found['wrong']} wrong, {found['no_answer']} without an answer, of {answered} checked " \
           f"({agreed['killed']} killed, {agreed['missed']} missed confirmed); " \
           f"{found['flaky']} skipped as flaky; {failed} runs failed; " \
           f"{skipped} commits skipped because their own tests fail"
    good = not found["wrong"] and not failed and found["no_answer"] <= NO_ANSWER_SHARE * answered
    # Agreeing only on easy "missed" answers from thinly tested projects proves little.
    enough = answered if min(agreed["killed"], agreed["missed"]) >= EACH_OUTCOME else 1
    return status(enough if answered or failed else 0, CHECKED_ANSWERS, good), text


def repeatable(results):
    changed, total = 0, 0
    for _, run in replays(results):
        flaky = {check["mutation"] for check in run["checks"] if check["verdict"] == "flaky"}
        for pair in run.get("repeats", []):
            if pair["mutation"] not in flaky:
                total += 1
                changed += pair["first"] != pair["again"]
    return status(total, CHECKED_ANSWERS, not changed), f"{changed} of {total} answers changed on a second run"


def complete(results):
    """Does --since select exactly the mutations on changed lines?"""
    checks = [entry["selection"] for r in results for entry in r.get("history", []) if "selection" in entry]
    checks = [c for c in checks if "expected" in c and (c["expected"] or c["unexpected"])]
    bad = sum(bool(c["skipped"] or c["unexpected"]) for c in checks)
    return status(len(checks), COMPLETE_COMMITS, not bad), \
        f"{bad} of {len(checks)} commits selected the wrong mutations"


def fast(results):
    """Include commits too large to replay by estimating from the project's measured pace.

    The first mutation is kept apart: it can include building every dependency once.
    """
    times = []
    for result in results:
        runs = [run for run in result.get("runs", []) if run["baseline"] and run["exit"] in (0, 3)]
        if not runs:
            continue
        baseline = statistics.median(run["baseline"] for run in runs)
        first = statistics.median(run["mutations"][0]["seconds"] for run in runs)
        rest = [mutation["seconds"] for run in runs for mutation in run["mutations"][1:]]
        pace = statistics.mean(rest) if rest else first
        between = statistics.median(  # restoring files and saving results
            (run["seconds"] - run["baseline"] - sum(m["seconds"] for m in run["mutations"])) / len(run["mutations"])
            for run in runs)
        times += [baseline + first + pace * (entry["mutations"] - 1) + between * entry["mutations"]
                  for entry in result["history"] if entry["mutations"]]
    if not times:
        return "NOT ENOUGH DATA", "no timed commits"
    quick = sum(t <= FAST_SECONDS for t in times) / len(times)
    slow = sum(t <= SLOW_SECONDS for t in times) / len(times)
    text = f"{quick:.0%} within 5 min, {slow:.0%} within 15 min, of {len(times)} commits " \
           f"(median {statistics.median(times) / 60:.1f} min)"
    return status(len(times), TIMED_COMMITS, quick >= 0.5 and slow >= 0.9), text


def useful(reviews):
    rated = [item for review in reviews for item in review["findings"] if item["rating"] and item["lang"] in REQUIRED]
    if not rated:
        return "NOT ENOUGH DATA", "nothing reviewed"
    found = collections.Counter(item["rating"] for item in rated)
    each = collections.Counter(item["lang"] for item in rated)
    share = found["gap"] / len(rated)
    return status(min(each[lang] for lang in REQUIRED), REVIEWED, share >= USEFUL_SHARE), \
        f"{share:.0%} worth a test, of {len(rated)} reviewed ({found['noise']} noise, {found['same']} no difference; " \
        + ", ".join(f"{each[lang]} {lang}" for lang in REQUIRED) + ")"


def safe(results):
    messes = [run["mess"] for _, run in replays(results)]
    messes += [run["repeat_mess"] for _, run in replays(results) if "repeat_mess" in run]
    stops = [r["cancelled"] for r in results if r.get("cancelled")]
    messes += [stop["mess"] for stop in stops]
    bad = sum(bool(m["files_changed"] or m["temporary"] or m["processes"]) for m in messes)
    bad += sum(1 for r in results if r.get("tree_unchanged") is False)
    slow = sum(1 for stop in stops if stop["stopped_after"] is None or stop["stopped_after"] > STOP_SECONDS
               or not (stop["summary"] or {}).get("report_finalized"))
    return status(len(messes), SAFE_RUNS, not bad and not slow), \
        f"{bad} messes in {len(messes)} runs; {slow} bad stops in {len(stops)} cancellations"


def main(out):
    results, reviews = load(out)
    for lang in REQUIRED + EXPERIMENTAL:
        rows = [r for r in results if r["lang"] == lang]
        broken = [r["name"] for r in rows if "broken" in r]
        print(f"\n{lang}" + (" (experimental)" if lang in EXPERIMENTAL else "") + (f"  ({len(broken)} evals broke: {', '.join(broken)})" if broken else ""))
        for name, (grade, text) in [
            ("Starts", starts(rows)), ("Right", right(rows)), ("Repeatable", repeatable(rows)),
            ("Complete", complete(rows)), ("Fast", fast(rows)), ("Safe", safe(rows)),
        ]:
            print(f"  {name:<11}{grade:<17}{text}")
    grade, text = useful(reviews)
    print(f"\nall required languages\n  {'Useful':<11}{grade:<17}{text}")


def review(out):
    """Print an unrated sheet of missed mutations, spread across projects and required languages."""
    results, _ = load(out)
    findings = []
    for result in results:
        missed = [{"name": result["name"], "lang": result["lang"], "commit": run["commit"], "rating": None,
                   **{key: m[key] for key in ("file", "line", "operator", "original", "replacement", "excerpt")}}
                  for run in result.get("runs", []) for m in run["mutations"] if m.get("outcome") == "missed"]
        findings += random.Random(result["name"]).sample(missed, min(REVIEW_PER_PROJECT, len(missed)))
    random.Random(0).shuffle(findings)
    findings = [item for lang in REQUIRED for item in [f for f in findings if f["lang"] == lang][:REVIEWED]]
    print(json.dumps({"ratings": RATINGS, "reviewer": None, "findings": findings}, indent=1))


def rate(out):
    """Ask about each unrated finding. Every answer is saved, so stopping is fine."""
    keys = {name[0]: name for name in RATINGS}
    for path in sorted(out.glob("review*.json")):
        sheet = json.loads(path.read_text())
        for number, item in enumerate(sheet["findings"], 1):
            if item["rating"]:
                continue
            print(f"\n{'-' * 80}\n{number} of {len(sheet['findings'])}: {item['name']}  {item['file']}:{item['line']}\n")
            print(f"{item['excerpt']}\n\n  Tests still pass after changing  {item['original']}\n"
                  f"                               to  {item['replacement'] or '(nothing)'}\n")
            for key, name in keys.items():
                print(f"  {key}  {RATINGS[name]}")
            while (answer := input("  q  stop for now\n> ").strip().lower()) not in (*keys, "q"):
                pass
            if answer == "q":
                return
            item["rating"] = keys[answer]
            path.write_text(json.dumps(sheet, indent=1))
    print("Everything is rated.")
