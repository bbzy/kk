# kk

kk is a version control system forked from Jujutsu (jj).

Build from this directory:

```nu
cargo build -p jj-cli --bin kk
```

The executable is `kk`. Git data is stored internally in a bare repository at
`.kk/repo/store/git`; colocation and external backing repositories are
unsupported. Only `.kk` metadata is opened; `.jj` is foreign VCS metadata and
remains protected against tracking and overwriting. Use `kk clone` to copy Git
history into a separate workspace. Internal identifiers and configuration
namespaces retain their upstream names, including `JJ_CONFIG`, the `jj-cli`
package, and the `JJ:` editor comment prefix.

`kk shallow` reclaims old published immutable history while preserving commit
IDs and current workspace files. See [shallow history](docs/shallow.md) for the
retention rules, operation-history reset, and subsequent fetch behavior.

## Usage

```shell
kk init my-repo
kk clone <git-url> my-checkout
kk status
kk log
kk help
kk help -k tutorial
```

Git commands are available directly as `kk clone`, `kk fetch`, `kk init`,
`kk push`, and `kk remote`. Use `kk migrate` to convert an existing colocated JJ
repository and its registered workspaces in place.

## Documentation

- [Tutorial](docs/tutorial.md)
- [Configuration](docs/config.md)
- [Command reference](docs/cli-reference.md)
- [Git compatibility and migration](docs/git-compatibility.md)
- [Shallow history](docs/shallow.md)

## Upstream and license

kk is derived from [Jujutsu](https://github.com/jj-vcs/jj). Upstream links,
compatibility identifiers, and copyright notices retain their original names.
The project is licensed under the Apache License, Version 2.0; see [LICENSE](LICENSE).
The inherited logo's attribution and license are in
[docs/images/LICENSE](docs/images/LICENSE). This is not a supported Google product.
