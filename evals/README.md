# Release evals

These decide when Mutie is ready for a first solid release, and what to work on
until then. Each question is one a new user would ask. **Rust, Go and JS/TS must
pass every row before the release.** Python ships labelled experimental: its results are
reported but don't hold anything back.

| Question | What we measure | Release bar |
| --- | --- | --- |
| **Starts** — does it work on my project? | Unmodified public projects whose own tests pass get through `init`, `list` and `check` | 80%, from at least 15 projects in a sample that didn't guide development |
| **Right** — can I trust the answer? | An independent referee edits the file, runs the project's own tests, and compares | 0 wrong and at most 5% without an answer, from at least 100 mutations including 30 killed and 30 missed |
| **Repeatable** — do I get the same answer twice? | `mutie rerun` of the same mutations | 0 changed, from at least 100 |
| **Complete** — does `--since` check everything I changed? | Its selection, compared with `git blame` and the lines beside removed code | 0 mutations skipped or added, from at least 20 commits |
| **Fast** — can I use it while I work? | Time for `mutie run --since` on real recent commits | Half within 5 minutes, 90% within 15, from at least 20 commits |
| **Safe** — does it leave my machine alone? | Changed files, leftover processes or copies, and Ctrl-C behavior | 0 messes; stops within 10 seconds with a saved report |
| **Useful** — is a missed mutation worth my time? | A person rates a random sheet of missed mutations | 60% worth adding a test, across 20 from each required language together |

JS/TS is measured with Vitest. The Node and Bun runners ship labelled experimental.
The referee runs the suite Mutie documents running, so for JS/TS it runs the Vitest
command from the project's scripts without any linting or type checks beside it.

Two checks are done by hand on the release candidate: a clean install on macOS and
Linux that reaches a first finding in 10 minutes using only the README, and green CI.

## Rules

- Don't change the bar to fit a result. Changing it is a product decision.
- Public projects are chosen by a search rule in `run.py`, without running Mutie.
  Don't swap out failures.
- The current `public.json` has 12 projects per language and is for finding problems.
  Once those are fixed, `pick` chooses 30 new ones per language for the real test and
  leaves out every project used before.
- Private projects count toward every row except **Starts**: they already guided
  development, so they would flatter it.
- **Fast** mixes two machines: containers are limited to four build jobs, so public
  timings are on the slow side. Don't run anything else during `replay`.
- "Not enough data" is not a pass. An eval that breaks is reported, not skipped.
- A commit is replayed only if its own tests pass, checked before Mutie runs. Skipped
  commits are counted in the output.
- Tests that disagree with themselves are excluded from **Right** and
  **Repeatable**, and counted in the output.

## Running them

Public projects run in a container with no access to your files or credentials.
Build the image again after changing Mutie:

```sh
docker build -f evals/Dockerfile -t mutie-evals .
evals/container.sh start
evals/container.sh replay
```

Your own projects run directly, in separate clones. List them in `evals/local.json`,
which Git ignores, using the same fields as `public.json` with `path` instead of `url`:

```sh
for stage in start replay; do
  python3 evals/run.py $stage --set local --projects evals/local.json \
    --work /path/to/scratch --out target/evals/local
done
```

Then print the scorecard, or a sheet of missed mutations to rate:

```sh
python3 evals/run.py score --out target/evals
python3 evals/run.py review --out target/evals > target/evals/review.json
python3 evals/run.py rate --out target/evals
```

`rate` saves every answer, so you can stop and continue later.

Finished projects are skipped; delete their files in `target/evals` to run them
again. `python3 -m unittest discover evals` checks that the evals can fail.

To choose a new public sample:

```sh
evals/container.sh pick > public.json && mv public.json evals/public.json
```
