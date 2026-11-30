# Install and invoke an external Input

An operator can import an unpacked plugin package and run its Input's
`can-resolve` and `resolve` methods on Linux. Core uses the published Plugin
API Composer package `0.19.1` for the manifest schema. The manifest must
declare WIT `stashd:plugin@0.19.0`; the process then negotiates RPC v1
separately.

```sh
export STASHD_PLUGIN_ROOT=/absolute/path/to/private/plugin-store
php tempest plugin:install /absolute/path/to/unpacked-package
php tempest input:external minimal-input "$revision" input can-resolve fixture:binary
php tempest input:external minimal-input "$revision" input resolve fixture:binary
```

Set `revision` to the SHA-256 returned by the install command. The plugin ID
and its declared version are manifest fields. The revision identifies the
installed paths, bytes and executable bits, including the manifest. The
component is a name within that manifest; the invocation is a fresh ID for
each call. Store the revision when a caller needs to repeat the exact package
selection. Core never substitutes a newer revision. The revision pins the
package, not the host OS libraries and interpreter.

Core copies the files to a private directory, validates the copy, and
registers it with a same-filesystem rename. It checks the digest on lookup.
Use a stable, operator-controlled import directory and a store owned by the
Core service account. The installer does not unpack untrusted archives, run
build hooks or grant privileges. It rejects links, special files, missing
executables and unsupported contracts, and limits package entries, depth and
bytes. The host checks that the artifact can be executed as a Linux program;
unsupported binary formats and absent interpreters fail during sandbox
startup. Direct registration is the production import boundary here; OCI
transport, tag selection and garbage collection are not part of it.

## Execution boundary

Run Core under an unprivileged service account on a Linux host that permits
Bubblewrap user namespaces. The runner uses `/usr/bin/bwrap`,
`/usr/bin/prlimit` and `/usr/bin/python3`. There is no unsandboxed fallback.
It starts the manifest program from `/plugin`, with a read-only package, a
small private `/tmp`, separate namespaces (including PID and network), no
host environment, and no inherited descriptors apart from the three
configured streams. Python closes those descriptors before replacing itself
with the launcher. The program may use system binaries and libraries from
the read-only `/usr`, `/bin`, `/lib` and, where available, `/lib64` mounts.
Keep secrets and writable service data outside those trees. No host
credential, Vault, or staging capabilities are granted.

Stdout carries frames; stderr is discarded. Hello allows up to 4096 bytes
and subsequent receive frames up to 1 MiB. Core honors the peer's advertised
receive maximum for outgoing frames. The runner validates message shape,
invocation and response IDs, and typed results. A false probe and a typed
`unsupported` resolution are normal results; bad frames and early exit are
execution failures. The only callback served here is bounded diagnostic
logging during `resolve`. Every call starts a fresh process and tears it
down when a result is accepted or the channel fails. The same teardown runs
on timeout or when a service caller's cancellation check requests it. The
console exposes the deadline; Operations cancellation is not wired up.

The launcher bounds wall time, per-process CPU time, address space, open
files, file size and temporary storage. There is no aggregate per-plugin
cgroup or process-count limit yet. Review that limitation, the runtime mounts,
and the deployment's kernel isolation policy before accepting arbitrary
third-party packages on shared workers.

## Core and Tempest integration

The current `dev` Integration department keeps configured Filesystem Inputs
in its existing in-process path. Its configuration and discovery services
do not install executable packages. External package import and invocation
use the same department and Tempest console, dependency injection,
configuration, filesystem helpers and logging. An installed snapshot and
its manifest are the registration record; an additional database record
would require synchronization with the directory rename and has no caller
in this milestone. Revisit that when Operations needs to retain or query
revision references.

The earlier Core host (`a4336d9`) supplied the Bubblewrap boundary and proved
four-byte framing practical. Its OCI activation and PHP registry selected
legacy manifest and lifecycle contracts. This runner adapts the isolation
policy and frame pattern without relying on that registry, PHP bootstrap,
path staging or old handshake assumptions.

Tempest's `ProcessExecutor` and `InvokedSystemProcess` were evaluated
against the installed implementation. `PendingProcess` accepts a fixed
stdin string; the invoked process exposes output and wait callbacks but no
interactive stdin or bounded frame reads before buffering. This runner needs
to write after hello and after callbacks, select readable/writable streams
against one deadline, reject an oversized frame before reading its body, and
discard stderr independently. The production-boundary tests exercise that
`proc_open` path. Revisit Tempest Process if it exposes these duplex controls.
Tempest's ordinary field rules and mapper do not validate a published JSON
Schema or detect duplicate names before JSON decoding. Opis validates the
published manifest schema (with its Unicode regex escapes translated to PCRE);
the small wire decoder checks exact WIT values without mapper coercion.

## Acceptance check

On a compatible Linux host with Core dependencies installed, `php` 8.5
available both to the shell and inside the system runtime mounts, Composer,
Git and `jq`, run:

```sh
./bin/verify-external-input.sh
```

It builds the independent fixture in an empty Composer root using public
SDK `v0.4.0` and API `v0.19.1`, checks their installed Git references, and
imports the built package via `plugin:install`. It invokes only production
console commands, checks both source outcomes and exact revision selection
after an upgrade, and tests manifest rejection, malformed and oversized
frames, early exit, timeout and process cleanup. It also tests stderr
separation, package read-only access, a writable private temp directory,
hidden host files and environment, closed inherited descriptors, and loss
of access to a live host loopback listener. These checks establish behavior
on that host; they are not a general sandbox security audit.
