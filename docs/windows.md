# Working on Windows

Jujutsu works the same on all platforms, but there are some caveats that Windows
users should be aware of.

## Line endings conversion

kk uses its own [EOL settings](config.md#eol-conversion-setting).
The default `working-copy.eol-conversion = "attributes"` converts only files
selected by repository `.gitattributes`; `auto` also detects unmarked text.
Participating text is stored with LF. `working-copy.checkout-eol = "native"`
uses CRLF on Windows; set it to `lf` to prefer LF. Per-file `eol=lf` and
`eol=crlf` rules take precedence. Git `core.autocrlf`, `core.eol`, and external
attributes do not configure kk's EOL policy.

Legacy `none`, `input`, and `input-output` modes override EOL attributes and
`checkout-eol`. The old `git` spelling is an alias for `attributes`.
Use `-text` to preserve bytes. Native LFS payload bytes are always preserved.

Changes to rules take effect at the next snapshot without rewriting files on
disk. New checkout writes use the destination revision's attributes. Existing
CRLF blobs are preserved under automatic detection; explicit `text` can normalize
them. Use `kk file list --eol` to inspect actual endings and rule sources without
snapshotting. `core.safecrlf` and encoding conversion are not implemented.

## Pagination

On Windows, `jj` will use its integrated pager called `streampager` by default,
unless the config `ui.pager` is explicitly set. See the [pager section of the
config docs](config.md#pager) for more details.

If the built-in pager doesn't meet your needs and you have Git installed, you
can switch to using Git's pager as follows:

```powershell
PS> jj config set --user ui.pager '["C:\\Program Files\\Git\\usr\\bin\\less.exe", "-FRX"]'
PS> jj config set --user ui.paginate auto
```

## Typing `@` in PowerShell

PowerShell uses `@` as part the [array sub-expression operator][array-op], so it
often needs to be escaped or quoted in commands:

```powershell
PS> jj log -r `@
PS> jj log -r '@'
```

One solution is to create a revset alias. For example, to make `HEAD` an alias
for `@`:

```powershell
PS> jj config set --user revset-aliases.HEAD '@'
PS> jj log -r HEAD
```

## WSL sets the execute bit on all files

When viewing a Windows drive from WSL (via _/mnt/c_ or a similar path), Windows
exposes all files with the execute bit set. Since Jujutsu automatically records
changes to the working copy, this sets the execute bit on all files committed in
your repository.

If you only need to access the repository in WSL, the best solution is to clone
the repository in the Linux file system (for example, in
`~/my-repo`).

If you need to use the repository in both WSL and Windows, one solution is to
create a workspace in the Linux file system:

```powershell
PS> jj workspace add --name wsl ~/my-repo
```

Then only use the `~/my-repo` workspace from Linux.

[array-op]: https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.core/about/about_arrays?view=powershell-7.4#the-array-sub-expression-operator

## Symbolic link support

`jj` supports symlinks on Windows only when they are enabled by the operating
system. This requires Windows 10 version 14972 or higher, as well as Developer
Mode. If those conditions are not satisfied, `jj` will materialize symlinks as
ordinary files.

kk uses its own working copy; Git working-directory settings do not control
symlink materialization in kk.
