"""Check that the evals can fail. Run with: python3 -m unittest discover evals"""
import argparse
import contextlib
import io
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock

sys.dont_write_bytecode = True
sys.path.insert(0, str(pathlib.Path(__file__).parent))
import run
import score

IDENTITY = {f"GIT_{who}_{what}": "eval@example.invalid" for who in ("AUTHOR", "COMMITTER") for what in ("NAME", "EMAIL")}


def mutation(original, replacement, text, **more):
    start = text.index(original)
    return {"id": 1, "file": "lib.go", "byte_start": start, "byte_end": start + len(original),
            "original": original, "replacement": replacement, **more}


class Referee(unittest.TestCase):
    source = "package lib\n\nfunc Add(a, b int) int { return a + b }\n\nfunc Spare() int { return 7 }\n"

    def setUp(self):
        holder = tempfile.TemporaryDirectory()
        self.addCleanup(holder.cleanup)
        self.root = pathlib.Path(holder.name)
        (self.root / "go.mod").write_text("module example.invalid/lib\n\ngo 1.24\n")
        (self.root / "lib.go").write_text(self.source)
        (self.root / "lib_test.go").write_text(
            'package lib\n\nimport "testing"\n\nfunc TestAdd(t *testing.T) {\n'
            '\tif Add(2, 3) != 5 {\n\t\tt.Fatal("wrong sum")\n\t}\n}\n')

    def verdict(self, reported, original, replacement):
        case = mutation(original, replacement, self.source, outcome=reported)
        result = run.judge(self.root, "go", case, 60)
        self.assertEqual((self.root / "lib.go").read_text(), self.source)
        return result["verdict"]

    def test_accepts_right_answers(self):
        self.assertEqual(self.verdict("killed", "a + b", "a - b"), "agree")
        self.assertEqual(self.verdict("missed", "7", "0"), "agree")
        self.assertEqual(self.verdict("build_failed", "7", "nope"), "agree")

    def test_catches_wrong_answers(self):
        self.assertEqual(self.verdict("missed", "a + b", "a - b"), "wrong")
        self.assertEqual(self.verdict("killed", "7", "0"), "wrong")
        self.assertEqual(self.verdict("killed", "7", "nope"), "wrong")
        self.assertEqual(self.verdict("error", "7", "0"), "no_answer")


class Selection(unittest.TestCase):
    def test_finds_skipped_and_unexpected_mutations(self):
        holder = tempfile.TemporaryDirectory()
        self.addCleanup(holder.cleanup)
        root = pathlib.Path(holder.name)
        git = lambda *args: subprocess.run(["git", *args], cwd=root, check=True, env={**os.environ, **IDENTITY})
        git("init", "-q")
        for text in ("one\ntwo\nguard\nfour\n\nsix\n", "one\nTWO\nfour\nsix\n"):
            (root / "a file.go").write_text(text)
            git("add", "-A")
            git("commit", "-qm", "change")
        parent, commit = (run.git(root, "rev-parse", name).strip() for name in ("HEAD~1", "HEAD"))
        self.assertEqual(run.changed(root, parent, commit, ["a file.go"]), {"a file.go": {2}})
        (root / "a file.go").write_text("one\nTWO\nsix\n")
        git("commit", "-qam", "remove")
        again = run.git(root, "rev-parse", "HEAD").strip()
        self.assertEqual(run.changed(root, commit, again, ["a file.go"]), {"a file.go": {2, 3}})
        every = [{"file": "a file.go", "line": n, "byte_start": n, "byte_end": n + 1, "operator": "x",
                  "original": "o", "replacement": ""} for n in (1, 2, 3)]
        with mock.patch.object(run, "listed", return_value=(every, None)):
            right = run.selection(root, commit, again, every[1:])
            wrong = run.selection(root, commit, again, every[:2])
        self.assertEqual((right["expected"], right["skipped"], right["unexpected"]), (2, [], []))
        self.assertEqual((len(wrong["skipped"]), len(wrong["unexpected"])), (1, 1))
        self.assertEqual(score.complete([{"history": [{"selection": right}] * 20}])[0], "PASS")
        self.assertEqual(score.complete([{"history": [{"selection": right}] * 20 + [{"selection": wrong}]}])[0], "FAIL")


class Mess(unittest.TestCase):
    def outcome(self, script, field="mess"):
        holder = tempfile.TemporaryDirectory()
        self.addCleanup(holder.cleanup)
        work = pathlib.Path(holder.name)
        root, fake = work / "project", work / "mutie"
        root.mkdir()
        (root / "kept.txt").write_text("original")
        for command in (["init", "-q"], ["add", "-A"], ["commit", "-qm", "one"]):
            subprocess.run(["git", *command], cwd=root, check=True, env={**os.environ, **IDENTITY})
        fake.write_text("#!/bin/sh\n" + textwrap.dedent(script))
        fake.chmod(0o755)
        before, run.MUTIE = run.MUTIE, str(fake)
        self.addCleanup(setattr, run, "MUTIE", before)
        return run.mutate(argparse.Namespace(work=work), root, ["run"])[field]

    def test_notices_each_kind_of_mess(self):
        self.assertEqual(self.outcome("exit 0"), {"files_changed": False, "temporary": [], "processes": []})
        self.assertTrue(self.outcome("echo changed > kept.txt")["files_changed"])
        self.assertTrue(self.outcome("echo new > added.txt")["files_changed"])
        self.assertEqual(self.outcome('touch "$TMPDIR/copy"')["temporary"], ["copy"])
        with mock.patch.object(run, "RUN_LIMIT", 1):
            self.assertNotIn(self.outcome("sleep 30", "exit"), (0, 3))
        left = self.outcome('sh -c "sleep 5; : $TMPDIR" >/dev/null 2>&1 &')["processes"]
        self.assertEqual(len(left), 1)


class Score(unittest.TestCase):
    def test_missing_evidence_is_not_a_pass(self):
        for grade in (score.starts([]), score.right([]), score.repeatable([]), score.fast([]),
                      score.complete([]), score.useful([]), score.safe([])):
            self.assertEqual(grade[0], "NOT ENOUGH DATA")

    def test_one_wrong_answer_fails_however_many_are_right(self):
        checks = [{"mutation": n, "verdict": "agree", "reported": ("killed", "missed")[n % 2]} for n in range(500)]
        result = [{"runs": [{"exit": 0, "checks": checks}]}]
        self.assertEqual(score.right(result)[0], "PASS")
        checks.append({"mutation": 501, "verdict": "wrong", "reported": "killed"})
        self.assertEqual(score.right(result)[0], "FAIL")

    def test_only_easy_answers_are_not_enough(self):
        checks = [{"mutation": n, "verdict": "agree", "reported": "missed"} for n in range(500)]
        self.assertEqual(score.right([{"runs": [{"exit": 0, "checks": checks}]}])[0], "NOT ENOUGH DATA")

    def test_rejected_projects_count_but_broken_ones_do_not(self):
        def project(started, passed=True, kind="public"):
            return {"set": kind, "started": started, "native": {"passed": passed}}
        self.assertEqual(score.starts([project(True)] * 15)[0], "PASS")
        self.assertEqual(score.starts([project(True)] * 14)[0], "NOT ENOUGH DATA")
        self.assertEqual(score.starts([project(True)] * 15 + [project(False)] * 4)[0], "FAIL")
        self.assertEqual(score.starts([project(False)] * 4)[0], "FAIL")
        self.assertEqual(score.starts([project(True)] * 15 + [project(False, passed=False)] * 4)[0], "PASS")
        self.assertEqual(score.starts([project(True, kind="local")] * 20)[0], "NOT ENOUGH DATA")

    def test_useful_needs_every_required_language(self):
        def sheet(**counts):
            return [{"findings": [{"lang": lang, "rating": rating} for lang, ratings in counts.items()
                                  for rating in ratings]}]
        gaps, noise = ["gap"] * 20, ["noise"] * 20
        self.assertEqual(score.useful(sheet(rust=gaps, go=gaps, js=noise))[0], "PASS")
        self.assertEqual(score.useful(sheet(rust=gaps, go=gaps, python=gaps))[0], "NOT ENOUGH DATA")
        self.assertEqual(score.useful(sheet(rust=gaps, go=noise, js=noise))[0], "FAIL")

    def test_large_commits_count_against_speed(self):
        runs = [{"baseline": 10, "seconds": 110, "exit": 0, "mutations": [{"seconds": 10}] * 10}]
        small = [{"mutations": 10}] * 20
        self.assertEqual(score.fast([{"runs": runs, "history": small}])[0], "PASS")
        self.assertEqual(score.fast([{"runs": runs, "history": small + [{"mutations": 400}] * 5}])[0], "FAIL")

    def test_building_dependencies_once_is_not_charged_to_every_mutation(self):
        runs = [{"baseline": 80, "seconds": 162, "exit": 0, "mutations": [{"seconds": 80}, {"seconds": 2}]}]
        grade, text = score.fast([{"runs": runs, "history": [{"mutations": 61}] * 20}])
        self.assertEqual(grade, "PASS")
        self.assertIn("median 4.7 min", text)

    def test_ratings_are_saved_as_they_are_given(self):
        with tempfile.TemporaryDirectory() as folder:
            sheet = pathlib.Path(folder, "review.json")
            finding = {"name": "p", "file": "a.go", "line": 1, "original": "<", "replacement": "<=", "excerpt": "x",
                       "rating": None}
            sheet.write_text(json.dumps({"findings": [finding] * 3}))
            with mock.patch("builtins.input", side_effect=["?", "g", "n", "q"]), \
                    contextlib.redirect_stdout(io.StringIO()):
                score.rate(pathlib.Path(folder))
            self.assertEqual([f["rating"] for f in json.loads(sheet.read_text())["findings"]], ["gap", "noise", None])


if __name__ == "__main__":
    unittest.main()
