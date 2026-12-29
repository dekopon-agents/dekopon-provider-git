# Clone one repository offline

Run from the checkout root with Python 3, Git including `git http-backend`,
and `dekopon-brokerd` 0.223.0 on `PATH`. If you already have `git-provider.wasm`,
run just the last line. The build uses the pinned Rust toolchain, cached Cargo
dependencies and `wasm-tools` (tested with 1.264.0).

```sh
cargo build --locked --offline --release --target wasm32-unknown-unknown
wasm-tools component new target/wasm32-unknown-unknown/release/dekopon_git_provider.wasm -o git-provider.wasm
python3 tests/verify_fetch_example.py
```

With Git provider 0.3.0 (SDK 0.128.0), expect this output.

```text
dekopon-brokerd 0.223.0
Materialized configuration OK
acme/app cloned with 3 authenticated requests
acme/other denied before HTTP
push refused before HTTP
Clean origin, workspace and command output
```

The [exercise](../../tests/verify_fetch_example.py) runs two copies of the same
repository on loopback. It creates a private temporary directory (0700), copies
the component and policy, and fills in the caller UID, loopback port and absolute
`secureFile` path in the JSON files below. It generates a disposable credential
(0600) outside the empty workspace. It runs
`dekopon-brokerd check --materialized "$dir/broker.json" --output json`
where `$dir` is that directory, then starts the broker with the same configuration.
The exercise removes its temporary directory on exit and skips the GitHub smoke test.

## What grants the clone

- [broker.json](broker.json) maps the test caller to a gateway that attests the
  synthetic subject for `tester`. The `reviewer` agent selects `drn:secret:git/app`
  by default for Git. Only `git.fetch` gets HTTP and read-write access to the
  conversation's workspace. Local `git.read` needs a separate read-only workspace
  grant. `git.hash` hashes stdin without storage. Neither needs HTTP or a login.
- [policies.cedar](policies.cedar) lets `tester` prompt `reviewer` and use
  `git.fetch` through it. Broker 0.223.0 permits default credential selections,
  so the `secret.use` rule forbids this login unless that principal and agent
  use the default for `git.fetch` via `httpBasic`.
- [secrets.json](secrets.json) binds the file as the password for
  `x-access-token`. The broker allows GET and POST on two exact paths.
  `allowQuery` allows a query on those paths. The provider fixes the discovery
  service and sends no query on the POSTs. A ref clone needs both
  `maxRequests` and `maxInjections` set to at least three.

The exercise runs `git clone --bare acme/app app.git` through the broker and
checks authentication on every request without printing the headers.

```text
GET  /acme/app.git/info/refs?service=git-upload-pack
POST /acme/app.git/git-upload-pack  (ls-refs)
POST /acme/app.git/git-upload-pack  (fetch)
```

The saved origin is `http://127.0.0.1:PORT/acme/app.git`, without userinfo.
`git clone --bare acme/other other.git` falls outside the binding. The provider
refuses `git push` and the binding excludes `/acme/app.git/git-receive-pack`.

For an existing read-only GitHub App installation, the broker can use a
repository-scoped installation token in place of the disposable file contents.
Keep it in a broker-only `secureFile` outside the workspace. Set `baseUrl` to
`https://github.com`, remove `allowPlaintextLoopback`, change `destinations` and
both `allowedHosts` to `github.com`, and replace `acme/app` in both exact paths.
Keep the token out of URLs and commands. The offline exercise needs no App.
