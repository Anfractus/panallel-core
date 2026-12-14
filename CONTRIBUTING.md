# Contributing to panallel-core

Thank you for helping make panallel-core better. The project grows with its
community: bug reports, ideas, documentation fixes and code are all welcome.

## Ways to help

- **Report a bug.** Open an issue with what you did, what you expected and what
  happened instead. Include your operating system, your terminal and the output
  of `panallel-core --version`.
- **Suggest an idea.** Open an issue and describe the problem you want solved.
- **Send a pull request.** Small fixes can go straight to a pull request. For
  bigger changes, open an issue first so we can agree on the approach before you
  spend time on it. Changes to the API should keep existing clients working:
  add optional fields, and never change what an existing one means.

## Development setup

See [Building from source](README.md#building-from-source) for what you need.
Before you open a pull request, run the same checks as CI:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The end-to-end tests start real terminals in a temporary state folder and stop
everything they started.

## Guidelines

- **English everywhere:** code, comments, commands, messages and documentation.
- **Never log what users type.** Terminal input and output, and environment
  variable values, must never reach the logs.
- **Keep platform code in one place.** Code for one operating system belongs in
  `crates/panallel-core/src/platform/`.
- **Test what you change.** Add or update tests, and make sure the checks above
  pass.
- **Keep pull requests focused:** one change per pull request, with a short
  description of what it does and why.

## Contributor License Agreement

Before we can merge your first pull request, you need to sign the
[Anfractus Contributor License Agreement](CLA.md). You will be asked to sign it
on your first pull request; it takes a minute and covers all your future
contributions to Anfractus projects.

You keep the copyright in your work. The agreement gives Anfractus the right to
use your contribution in its projects under any license: the project's open
source license, other open source licenses, or proprietary ones.

## Security

Please do not report security problems in public issues. See
[SECURITY.md](SECURITY.md).

## License

panallel-core is licensed under the
[GNU Affero General Public License v3.0](LICENSE) (AGPL-3.0-only). The name and
logo are covered by the [trademark policy](TRADEMARKS.md).
