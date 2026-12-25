# Security policy

## Reporting

Report suspected vulnerabilities privately through GitHub's security-advisory flow for
`dekopon-agents/dekopon-provider-git`. Do not include private repository content in a public issue.
Every published version is immutable; a fix is released as a new version.

## Authority boundary

`git.read` reads the conversation's workspace pool through `dekopon:storage/workspace` only
(`open`, `stat`, `list`, `read-at`) and calls nothing that writes. The pool is the one the broker
prepared from the attested conversation; nothing in the proposal names it. The proposal names a
repository directory and git arguments. The provider refuses a repository path with a `..`
component and takes a leading `/` as the pool's root, and every path it opens is that directory
joined to a path the provider built: `HEAD`, `packed-refs`, `shallow`, `index`, `objects/...`, or a
ref name that passed git's ref-name rules (no `..`, no component starting with `.`). `status` also
opens files of the checkout, each at a name the pool listed there. Symbolic refs are followed only to `refs/...`, five deep.
An `objects/info/alternates` file is refused rather than followed. Pathspecs and `REV:PATH` paths
are matched inside git trees and never opened as files.

`git.hash` reads piped stdin and nothing else; it declares no import beyond stdio. The broker
grants each capability on its own: `git.read` needs the workspace read-only and `git.hash` needs no
storage, so a hash grant reads no repository.

Handwritten code performs no WASI filesystem, network, subprocess, environment, clock or random
operation, and contains no `unsafe`; the only `unsafe` is wit-bindgen's export glue. The component
imports `dekopon:stdio/streams` and `dekopon:storage/workspace`, and `commandWords` is `["git"]`.

`run-command` maps the `git` word to a proposal: `rev-parse`, `log`, `show`, `diff` and `status` to
`git.read`, `hash-object --stdin` to `git.hash`. Every other git command, and `hash-object -w`, is a usage
error. A proposal is authorized by the broker exactly as a direct call.

The security boundary is the validated component plus a correctly configured Dekopon host. The
host enforces the proposal size, linear memory, fuel, deadline, the pool, read-only access and the
per-invocation storage budgets. The provider counts its own reads and calls and refuses before the
host's default 16 MiB and 4,096-call budgets (`status` has the larger ones of `git.fetch`), and bounds output to 8 MiB, one object to 8 MiB and
hashed stdin to 16 MiB, so an oversized request fails with exit 128 and a message instead of a host
failure.

## Untrusted repository content

Pack and loose objects are parsed with gix component crates (`gix-pack`, `gix-object`,
`gix-hash`, `gix-zlib`) and git's delta format is applied by the provider with bounds checks on
every copy. Inflated sizes are checked against the entry header, delta chains are bounded, and
decoded objects are cached up to 8 MiB per call. A corrupt repository fails with exit 128.

## Supply chain

`Cargo.lock` pins every transitive version and checksum. The SDK, testkit and broker host are
pinned to one dekopon commit until a dekopon release carries the workspace bindings, and
`cargo-deny` allows that one git source. CI builds the component reproducibly with the shared
provider workflows.
