# Clean-Room Issue Fixes and Strict CI Test Gating

All fixes and features are implemented clean-room from issue reports and our own codebase inspection—never copied from external open pull requests on the upstream repository—and developed on dedicated feature/fix branches (`fix/...`, `refactor/...`, `feat/...`) with regression tests for every engine or extension bug. CI (`build.yml`) must fail the build whenever `cargo test -p swiftget-engine` or extension tests fail, replacing the inherited behavior that logged a warning and exited with status `0`.

## Considered Options

- **Cherry-picking upstream PRs**: Faster for isolated issues, but introduces mixed code styles, conflicts with our incremental refactoring, and unclear contribution provenance in a private fork.
- **Advisory-only engine tests in CI**: Allows broken builds to produce installers and masks regressions during large file splits.

## Consequences

- `main` remains continuously green and verifiable before any refactor or release step.
- Any pre-existing flaky or failing engine test must be fixed or explicitly quarantined with a tracked reason rather than silently ignored.
