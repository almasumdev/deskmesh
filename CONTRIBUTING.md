# Contributing to DeskMesh

Thanks for helping. Bug reports, testing on systems the maintainer doesn't have, and code are all welcome.

## Reporting bugs

Open an [issue](https://github.com/almasumdev/deskmesh/issues/new/choose) and include:

- The DeskMesh version (shown under About) on each computer, and their systems.
- What you did, what you expected, and what happened.
- The log, if you can. Under **Diagnose**, choose *Open log folder* and attach `deskmesh.log`. Remove anything you don't want to share first.

Security problems go through [SECURITY.md](SECURITY.md) instead.

## Changing the code

1. Open an issue first for anything larger than a small fix, so we can agree on the approach.
2. Fork the repository and make your change on a branch.
3. Make sure these pass:

   ```sh
   cargo fmt --all
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```

4. Open a pull request saying what changed and why, and how you tested it, especially on which systems.

### Guidelines

- **Keep the engine pure.** `deskmesh-core`'s engine does no input or output itself, so its behaviour is covered by fast unit tests. New behaviour there needs a test.
- **Stay compatible.** Computers update one at a time. A change to the messages between computers must still work with the previous version, or raise `OLDEST_COMPATIBLE_PROTOCOL` with a good reason. See `deskmesh-proto`.
- **Plain words in the app.** Text in the app is short, plain and free of jargon.
- **Dependencies** must have permissive licenses. `cargo deny check` enforces this.
- **Write it yourself.** Don't copy code from other projects. A different license would make it impossible to include.

## License of contributions

DeskMesh is under the [PolyForm Noncommercial License 1.0.0](LICENSE). By opening a pull request, you agree that your contribution is licensed under the same terms. You also agree that the maintainer may release it under other terms in the future, for example a more permissive license.
