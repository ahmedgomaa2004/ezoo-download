# Windows x64-First Scope and Incremental Modular Refactoring

Phase 1 development targets **Windows x64** (`crates/engine`, `crates/app`, `crates/host`, and `extension/`) exclusively, deferring Windows 7/8/8.1 legacy builds, Android (`android/`, `crates/android`), and Linux/macOS packaging until the core engine and desktop experience stabilize. Rather than freezing bug fixes for an upfront rewrite, we split monolithic files (`manager.rs`, `main.rs`, `dialogs.slint`, `app.slint`, `background.js`, `ytdlp.rs`) incrementally right before executing deep bug fixes in each area, protected by automated tests.

## Considered Options

- **All-platforms simultaneously**: Maintains Android, Win7 legacy, and Linux/macOS alongside Win64, multiplying CI time and build breakage during structural refactors.
- **Big-bang upfront refactor**: Splits all 15,000+ lines of monolithic files before touching any bug, increasing regression risk and delaying high-impact fixes like extension conflicts.

## Consequences

- `crates/engine` must remain platform-neutral so Phase 1 engine hardening automatically benefits Android, Linux, and macOS in later phases.
- The Windows 7 legacy CI job is switched to manual/release-only triggers so everyday Win64 CI runs stay fast.
