# Contributing to tellus

Thank you for considering a contribution. Bug reports, fixes, documentation and new features are
all welcome.

For anything beyond a small fix, please open an issue first and describe what you want to change.
The core, persistence and the cluster are held together by guarantees spanning several files, so
agreeing on the approach before the code saves both of us a rewrite.

A vulnerability is the one thing never to report in a public issue; see the
[security policy](SECURITY.md).

## Who contributes

tellus welcomes contributions from people who engage with the project. Using AI tools is fine, but
you are the author: you understand every line you submit, you answer review questions yourself,
and you stay with your pull request until it is merged or closed. Before you work on an existing
issue, say so on the issue and agree on the approach with us. Pull requests from autonomous agents,
or from accounts which open pull requests across many unrelated projects without engaging, are
closed without review.

## Working on an issue

Issues are tracked in the [tellus project](https://github.com/orgs/tellus-rs/projects/1), which adds
every new issue automatically. An issue has a priority in the project before work on it starts. Its
status is GitHub's own issue status, and the project's Status field mirrors it.

Whoever takes an issue assigns themselves, which moves it to Todo, and sets it to In progress when
the work starts; linking a draft pull request does the same. The pull request names the issue in its
description: `Closes #<n>` if it resolves the issue, `Part of #<n>` otherwise. A pull request which
closes the issue moves it to In review once it is ready, and to Done once it is merged. `Part of`
does not link the pull request to the issue, so its status does not move. Once such a pull request
is merged, a comment on the issue says what remains.

Setting a priority or a status needs triage access, so for an outside contribution a maintainer
does it.

## Building and testing

The [README](README.md#development) lists the tools you need: `just`, `cargo-hack`,
`cargo-minimal-versions`, `taplo`, `jq`, Python 3.11 or later, the nightly toolchain matching the
pinned stable one, and Docker for the PostgreSQL tests. Then
run the full local gate before you open a pull request:

```sh
just all
```

`just all` checks and lints every feature combination, runs the tests, builds the documentation and
formats Rust and TOML. Use `just fmt` rather than `cargo fmt`, since the rustfmt configuration
needs nightly.

The `__internal` feature of `tellus` is test and bench support for tellus itself, such as the fault
injection of the remoting test. It is not public API and may change in any release.

## Commits and pull requests

A pull request consists of exactly one commit, which CI enforces. Squash your changes and force
push when you address review comments.

The commit message is a single subject line of at most 72 characters, without a body, following
[Conventional Commits](https://www.conventionalcommits.org), for example `fix(cluster): refuse a
zero leave_timeout`. release-plz builds the changelog from these subjects, so the subject is what
users will read.

A change adds a release note if a user needs more than its commit subject to act on it or to know
about it. That is a breaking change which the compiler does not explain or which needs manual steps,
such as a statement against a database; a noteworthy new capability, such as tracing, metrics or a
further codec; or a change of observable behavior without a compile error, such as log fields or
config parsing. A bug fix, a refactor, documentation, an internal change, a small API addition and a
rename the compiler points to get none, unless they are one of these. The note is a Markdown file of
its own in the crate's `release-notes/` directory, named after the issue or the change, e.g.
`311-table-rename.md`. It opens with a `###` heading and says what changed, why, and what a user has
to do. The note goes in front of the changelog in the GitHub release of the crate's next version,
and the file stays where it is. `python3 -I .github/release/release_notes.py tellus-v<next version>`
previews that release.

Sign off your commit with `git commit -s`. The `Signed-off-by` trailer certifies that you may
contribute the change under the project's license, as the
[Developer Certificate of Origin](https://developercertificate.org) states.

If your change makes a statement on [tellus.rs](https://tellus.rs) false, say so in the pull
request's description. The website is updated after each release, and the hint makes sure that
statement gets fixed.

## Code and documentation

The [conventions](AGENTS.md#conventions) cover the code style, item order, comments and writing
style. Two of them catch most first contributions: use US English spelling, in identifiers too, and
no em or en dashes as punctuation.

A crate declares each dependency with `workspace = true` and nothing beside it but `features` and
`optional`. The root [Cargo.toml](Cargo.toml) holds the version requirement of every dependency
with `default-features = false`, but no features, so every crate names the features it uses.
`just lint` checks both.

A version requirement is raised only for a breaking release, for something newer tellus starts
using, or for a needed security or bug fix. It is never raised on a schedule, and it is not lowered
to an absolute minimum.

The documents in [docs](docs) are the authoritative description of how tellus works:
[actors.md](docs/actors.md) for the core, [persistence.md](docs/persistence.md) for event sourcing
and [cluster.md](docs/cluster.md) for the cluster. Read the relevant one before changing the code
it describes, and keep it consistent with your change. The integration tests in
[tellus/tests](tellus/tests) encode the same guarantees.

A change to the cluster's wire format updates the pinned-byte tests in
[frame.rs](tellus/src/cluster/frame.rs).

A change to the schema of the PostgreSQL stores names what changes in its commit subject. An
application which creates the tables itself learns of the change from the changelog.

## Performance

The per pull request benchmark comparison is a hint and never a verdict, since a single run varies
by tens of percent on identical code. A change to code the benchmarks run is judged by the
[stack sweep](.github/stack-sweep/README.md) instead, which a maintainer starts by labeling your
pull request.

## License

tellus is licensed under the [Apache 2.0 License](LICENSE). Every contribution submitted for
inclusion is licensed under the same terms, as section 5 of the license states.
