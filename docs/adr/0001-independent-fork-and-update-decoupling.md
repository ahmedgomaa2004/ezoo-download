# Independent Fork, Deferred Rebrand, and Update Decoupling

This repository is developed independently in a private repository (`ahmedgomaa2004/ezoo-download`) rather than tracked as an upstream-syncable fork of `AhmedEzo686/ezoo-download`. To prevent local builds from pulling upstream installers or failing against a private GitHub release endpoint, we immediately repoint the self-updater to our own repository and introduce an explicit **Update Policy** (`Manual` / `Notify` / `Auto`) defaulting to `Manual`, while deferring full product rebranding and Ed25519 release key generation until public distribution is decided.

## Considered Options

- **Upstream-syncable fork**: Preserves easy rebasing against upstream, but constrains refactoring of monolithic files (`manager.rs`, `main.rs`, `dialogs.slint`) and leaves product direction coupled to upstream.
- **Immediate full rebrand**: Renames binaries, crates (`swiftget*`), `%APPDATA%` paths, and Native Host IDs upfront, creating high churn across installers and extensions before the final brand name is chosen.

## Consequences

- Existing internal identifiers (`EzooDownload`, `swiftget`, `com.ezoo.download`) remain temporarily intact so Phase 1 stays focused on stability, architecture, and bug fixes.
- Installed private/development builds will never silently contact or update from the upstream repository.
