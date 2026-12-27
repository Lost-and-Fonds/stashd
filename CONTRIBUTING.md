# Contributing to Stashd Core

Keep relational persistence model-first in Laravel Rust and keep SQL strings
out of application code. See [the database access rules](AGENTS.md) and
[verification commands and coverage](docs/verification.md). Run the relevant
checks before submitting a change.

Submit original or appropriately licensed contributions to Core under
[AGPL-3.0-only](LICENSE). Identify the source, revision, licence and required
notices for imported material in the pull request. The [Plugin API](https://github.com/Lost-and-Fonds/plugin-api)
owns the language-neutral contract. The released independent
[Rust protocol crate](https://github.com/Lost-and-Fonds/stashd-rust-protocol/blob/main/Cargo.toml)
uses MIT; the separate Rust SDK is planned to use MIT. Independent plugin
packaging tools default to MIT. Existing third-party material keeps its
applicable licences.

AGPL section 13 covers corresponding-source access for users interacting
remotely with a modified version. Distribution of executables or container
images has separate corresponding-source and third-party notice requirements.
Report vulnerabilities through the [private reporting route](SECURITY.md).
