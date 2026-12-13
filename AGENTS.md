# rust-ma-zscheme - Agent Notes

## Repository role

This workspace owns the reusable zscheme evaluator and host contracts. Platform I/O belongs behind `ma_zscheme::SchemeCtx`; evaluator code must not depend on Operator, the native CLI, Kubo, or browser APIs.

## Workspace layout

This is a **virtual workspace**: the root `Cargo.toml` is `[workspace]`-only
and has no `[package]`. Every published crate lives in a member directory:

| Crate | Directory | crates.io package |
|---|---|---|
| Scheme evaluator and host contracts | `ma-zscheme/` | `ma-zscheme` |
| Native host, bootstrap, daemon/IPC | `ma-zscheme-host/` | `ma-zscheme-host` |
| YAML mapping extensions | `ma-zscheme-yaml/` | `ma-zscheme-yaml` |
| IPFS/IPLD helpers | `ma-zscheme-ipfs/` | `ma-zscheme-ipfs` |

The workspace root holds only the workspace manifest, `Cargo.lock`, and
top-level docs/scripts. It must never contain crate source: a root-level
`src/` or `[package]` is orphaned code that is never compiled, tested, or
published, but looks real to an agent. The evaluator and its Scheme builtins
(e.g. `ok?`, `ok-reply?`, `err?`, `ok-val`, `err-msg`) live in
`ma-zscheme/src/` — today the flat `ma-zscheme/src/eval.rs`. Before editing
any `.rs` file, confirm it sits under a member directory; a change anywhere
else silently misses the published crate.

> 2026-08-30: the `ok-reply?` builtin and the `eval/` module split were
> committed to a stray root `src/`, so published `ma-zscheme` 0.6.0 shipped
> without `ok-reply?` and consumers failed with `undefined: ok-reply?`. The
> stray directory was deleted (`368c2cf`) and the fix re-applied to
> `ma-zscheme/src/eval.rs` (`e3c30c9`, v0.6.1). Never recreate a root `src/`.

## Agent rules

- Write DRY, KISS code: avoid duplicated logic and prefer the simplest
  implementation that meets the requirement.
- Crate source lives only in member directories — see "Workspace layout".
  Never create or edit a root-level `src/`; it is orphaned code that is
  never compiled, tested, or published.

## Identity bootstrap and locking

`ma-zscheme-host::bootstrap` owns native identity creation, bundle migration
and DID publication. Hold the advisory lock on `<config>.lock`
(`IdentityLock` in `bootstrap.rs`) across config load, first-use generation and
the bundle migration rewrite: concurrent daemons must never generate competing
identities or observe half-written files. `gen_headless`
(`--gen-headless-config`) takes the same lock.

ma-core's `write_secure` truncates in place, so this lock is what keeps
concurrent zscheme processes from corrupting one another's config or bundle.
It does not protect against a different program writing the same path. A
bundle written by ma-core 0.16 or earlier (32-byte `did_encryption`) cannot be
read by ma-core 0.17+ (64-byte ML-KEM-768 seed); `load_secret_bundle` reports
that case with a migration hint rather than a bare length error.

## Content access contract

Content references are literal data unless an explicit primitive consumes them:

- `(ipfs-get #/ipfs/<cid>)` returns `SchemeVal::Bytes`.
- `(ipfs-cat #/ipfs/<cid>)` returns UTF-8 text.
- `(ipfs-name-resolve #/ipns/<name>)` returns the current `/ipfs/<cid>` path without fetching its content.
- `(include #/ipfs/<cid>)` fetches and evaluates Scheme source.

`ipfs-get` and `ipfs-cat` may also consume supported IPNS/IPLD paths. Never make a bare path, parenthesised path, config setter, or command splice fetch content implicitly. Byte values are opaque: do not stringify or splice them into terminal commands.

## Signed statements

Two host-backed primitives issue and check portable statements:

- `(sign value)` returns `SchemeVal::Bytes` holding a tagged `COSE_Sign1`.
  A `SchemeVal::Bytes` argument is signed as-is; any other value is CBOR-encoded
  first. The host chooses the signer and the payload issuer; the primitive has
  no key or issuer argument.
- `(verify signed-bytes)` returns `SchemeVal::Map {issuer, data}`, where `data`
  is `SchemeVal::Bytes`. The host resolves the signer and enforces the issuer
  binding.

Hosts implement `SchemeCtx::sign` and `SchemeCtx::verify`; both default to a
fail-closed error. `VerifiedCose { issuer, data }` is the host-side result type.
Only the outer object is verified. A nested `COSE_Sign1` is ordinary data, so
signing an already-signed value nests it and forms an attestation chain without
a separate protocol. Verification is always explicit; no primitive chain-
verifies and no host should verify incoming actor content automatically.

## Local path syntax

Inside Scheme parentheses, source uses hash-dot syntax exclusively for local paths: `#.my.path`. Bare dot paths must remain rejected as Scheme list heads. This restriction does not alter a host application's terminal command grammar outside Scheme expressions. `SchemeCtx::eval_dot` receives the normalised path without the leading `#`.

## Host boundaries

- Keep `SchemeCtx::fetch_path`, `fetch_bytes`, and `resolve_ipns` platform-neutral.
- `SchemeCtx::random_bytes` is the entropy boundary for `(random)`.
  Hosts must use a cryptographically secure source and must fail rather than
  substitute deterministic or presentation-grade randomness.
- Hosts must preserve `SchemeVal::Bytes` as CBOR byte strings and string-keyed `SchemeVal::Map` values as CBOR maps.
- The native host exposes `.my.identity.did` as the daemon's own bare DID. The
  whole `.my.identity.*` subtree is host-owned and read-only; it must never be
  written through to the profile registry, so shared zscheme libraries can read
  the local DID on every host without a separate sandbox escape.
- Outbound actor and text messages use that bare DID as `from`. A fragment
  names a real entity or service target, never the sender; do not mint `#inbox`
  or any other fragment merely to qualify the identity.
- IPNS name resolution belongs in `ma_core::IpfsGatewayResolver`; hosts call it instead of implementing gateway selection or response parsing themselves.

## Multi-repository development

Intra-workspace dependencies use Cargo's standard `path` + `version` form,
declared once in `[workspace.dependencies]` and inherited with
`ma-zscheme = { workspace = true }`. Locally and in CI, Cargo builds the
sibling source from this workspace; `cargo publish` removes the `path` and
publishes the semver requirement. Never declare a workspace member as a
registry-only requirement: that makes single-crate targets such as
`cargo test -p ma-zscheme` unresolvable until the sibling version is on
crates.io, and it tests the published crate instead of the code under edit.

Release in dependency order: publish `ma-zscheme` before publishing
`ma-zscheme-host`, `ma-zscheme-yaml`, or `ma-zscheme-ipfs`. `cargo publish`
verifies the package against the registry with the `path` removed, so it fails
if the required sibling version is missing. Use `cargo publish --dry-run` to
check packaging before the real publish. Do not add local path overrides or
`--config patch.crates-io...` workarounds to the Makefiles or committed
configuration.

CI tests only the crate named by a release tag (`<crate>-vX.Y.Z`). Branch and
pull-request runs test the workspace. A tag that does not name a crate fails
the workflow rather than falling back to a workspace or all-crate build.
