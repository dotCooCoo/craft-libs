# Local vello_cpu 0.2.0 copy

This is the crates.io vello_cpu 0.2.0 package (Apache-2.0 OR MIT) with the local patches listed below.
`.cargo_vcs_info.json` names the commit it was packaged from, `7073a85d61ee099d1d3595651ddf92302b074348`, in
[linebender/vello](https://github.com/linebender/vello/tree/7073a85d61ee099d1d3595651ddf92302b074348/sparse_strips/vello_cpu).

Every file here except this one, `SOURCE.json` and the files in the table below is byte for byte the file in the
`.crate` archive. `SOURCE.json` records the hash of the `.crate` download (`source_archive_sha256`) and, for every file,
the hash in the package (`source_sha256`) and the hash here (`sha256`). No file of the package is left out.

## Local changes

| File | Change |
|---|---|
| `src/dispatch/multi_threaded.rs` | With the feature `multithreading`, `RenderContext::flush` blocks until a worker thread sends a result or all of them have ended. The package asks for results in a loop, which keeps one processor core busy for as long as the workers run. A code comment labels the change `Craft patch (flush blocks)`. Tests cover it. |
| `CHANGELOG.md` | Links to the changelogs of other crates have their full address |

Every change here updates this table and `SOURCE.json` in the same commit.

## Using it

The directory is excluded from the workspace, and the workspace itself uses vello_cpu 0.2.0 from crates.io. An app that
uses vello_cpu 0.2 takes this copy with an entry in its own root manifest:

```toml
[patch.crates-io]
vello_cpu = { git = "https://github.com/storytold/craft-libs", rev = "…", version = "=0.2.0" }
```

This repository has two packages with the name vello_cpu: this one and 0.0.8 in `vendor/vello_cpu`. The `version` tells
Cargo which one the entry means. Without it, Cargo stops with "resolved to more than one candidate". An app that uses
both gives each entry a key of its own and the name in `package`:

```toml
[patch.crates-io]
vello_cpu = { git = "https://github.com/storytold/craft-libs", rev = "…", version = "=0.0.8" }
vello_cpu_02 = { package = "vello_cpu", git = "https://github.com/storytold/craft-libs", rev = "…", version = "=0.2.0" }
```

`bash scripts/test-pdf-backends.sh vello` runs the unit tests of both copies.
