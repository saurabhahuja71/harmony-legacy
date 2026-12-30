# Harmony deterministic evaluation suite

`harmony eval --all --format json` runs the ten machine-checkable contract cases used to guard completion policy: feature/test, failing-test repair, compile checks, multi-file edits, validation, refactoring, recovery, stuck handling, inspect-only behavior, and GitLab credential safety. Fixture execution runs under `/scratch/tmp/harmony-eval` in CI/integration environments.
