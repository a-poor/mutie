# Vitest fixture

A small project with one JavaScript and one TypeScript file. Mutie's opt-in Vitest
tests copy it, so install its dependencies in a copy too:

```sh
cp -R tests/fixtures/vitest /tmp/mutie-vitest
npm install --prefix /tmp/mutie-vitest --save-dev --save-exact --ignore-scripts vitest@4.1.9
MUTIE_VITEST_FIXTURE=/tmp/mutie-vitest cargo test --test vitest_workflow -- --ignored --test-threads=1
```

Use another version after `vitest@` to test it; CI runs 1.6.1, 4.1.9 and 5.1.2.

Each source file has three Boolean literals. Flipping the return value of `enabled`
or of `fallback(true)` fails a test. Flipping the last `false` doesn't, until a test
expects `fallback(false)` to be `false`.
