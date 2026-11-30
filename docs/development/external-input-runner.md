# Install and invoke an external Input

An operator can import an unpacked plugin package, resolve a source, and discover
its Items through Operations on Linux. Core uses the published Plugin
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

## Configure and discover an Input

After configuring an operational PostgreSQL 18 database:

```sh
php tempest operations:install
php tempest input:create-external minimal-input "$revision" input fixture:binary
php tempest stash:input:attach <stash-uuid> <configured-input-uuid>
php tempest input:discover <configured-input-uuid>
php tempest operations:work --once
php tempest operations:inspect <assignment-id>
php tempest input:discovery <run-uuid>
php tempest input:discoveries <run-uuid>
php tempest stash:items <stash-uuid>
php tempest input:acquire <run-uuid>
```

`input:create-external` probes and resolves the same opaque source with the
selected plugin, revision and component. It saves those three selectors plus
the plugin's resolved Input ID. Repeating the same resolution at that revision
returns the existing configured Input. The configuration UUID is Core's Input
identity; `stash:input:attach` creates a separate StashInput relationship.
Discovery receives the plugin's resolved ID on the wire.

`input:discover` saves a Discovery Run before requesting an Assignment.
Each worker execution has its own Attempt and launches a fresh RPC invocation.
The Assignment refers to the run; the run snapshots the exact configuration,
intent and refresh baseline, so retry never chooses the newest package.
A missing pin fails explicitly; keep installed revisions available while their
runs can still resume. If Operations exhausts its retries, admitting the same
unfinished run again retains its checkpoint and pin. Pass the same intent when
readmitting it. A deliberate new run at another revision requires configuring
that revision explicitly as a separate Input. Moving an existing Input and its
Catalogue/source identities to another revision is a separate lifecycle decision.

The default intent is `complete`, with no prior baseline. Use `--intent=refresh`
to supply the last exhaustive baseline for that configured Input, if present.
Only another exhaustive finish can replace or clear it; partial and indeterminate
finishes record their evidence and leave it intact. A finished run has no
continuation. The PostgreSQL migration adds the nullable per-Input baseline and
uses JSON rather than JSONB for stored Items and coverage so escaped NUL values
in WIT strings survive. Allow for table locks and rewrites during migration.

### What completion means

Previously, the Filesystem adapter was the only discovery path from Operations;
the external runner stopped after source resolution. Both now deliver batches
to the same discovery coordinator and store. Operations owns the Assignment,
Attempt and retries. The store owns the run, continuation and coverage. A
worker batch uses Operations' publication authority and the shared application
connection. It checks the current Attempt and its session claim, then saves
the Items and next position or terminal coverage in one short transaction.
No transaction stays open between callbacks or while waiting for the plugin.

The runner replies with success only after that transaction returns. Validation
failures close the invocation; count violations and commits after a terminal
batch receive a rejection. If the storage outcome is uncertain, Core closes
the channel rather than promising acceptance or rejection. A new Attempt reads
the committed position from PostgreSQL. If the terminal transaction committed,
Core uses the saved outcome even if the acknowledgement, lifecycle response or
worker was lost. A lifecycle success on its own does not complete discovery.
An unfinished run can retain earlier Items and report an error; its `running`
status means resumable. Use `operations:inspect` to see the Assignment's state.

On completion the existing Catalogue path allocates stable Item identities
and adds them to attached Stashes. This also applies to valid observations from
a partial or indeterminate finish; discovery does not establish deletion or
acquisition. External observations await an acquisition adapter. `input:acquire`
reports `blocked` and queues no Filesystem work. External acquisition,
including writers, receipt adoption, and Vault recovery and verification, is
a separate milestone. The optional downstream source is retained in the Item;
this path does not route it to another Input.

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
execution failures. Resolution permits bounded logging. Discovery permits batch
commits, logging and progress reports. Other callbacks and resource handles
are rejected. Every call starts a fresh process and tears it down when a result
is accepted or the channel fails. A graceful Operations worker stop (`SIGTERM`
or `SIGINT`, with `pcntl` enabled) and loss of Attempt authority cancel an ongoing
external invocation and its sandbox descendants. Already accepted batches
survive; the existing Operations retry or delivery recovery policy governs
what happens next. This is not a permanent Assignment cancellation or run
abandonment command.

The launcher bounds wall time, per-process CPU time, address space, open
files, file size and temporary storage. Discovery caps each batch at 100 Items,
each invocation at 1,000 callbacks (including at most 100 diagnostic callbacks),
and transport time at 60 seconds. PostgreSQL work and waits within a synchronous
callback can outlast a transport deadline or delay cancellation until the
database call returns. Individual frames are bounded, but batches can still
consume database and WAL space across callbacks and invocations. In particular,
there is no aggregate per-plugin cgroup or process-count limit. These limits do
not make arbitrary third-party packages safe on shared workers. Source IDs also
have to fit the existing nonempty PostgreSQL text/index keys; an unstoreable
batch fails atomically.

## Core and Tempest integration

Filesystem Inputs keep their in-process adapter and shared discovery store.
External configuration reuses the Integration table; registering executable
packages still belongs to the private snapshot store. Tempest owns configuration
queries, batch validation and schema migrations. The worker fence owns the
transaction because it must include both the live Attempt check and those
Tempest writes. The injected Tempest application connection uses that same
DBAL session; a separate transaction would fail to fence the mutation. The
migration uses Tempest's `AlterTableStatement` for the new column. Its current
`JsonStatement` emits `JSONB`, and `ModifyColumnStatement` does not support
PostgreSQL's `ALTER COLUMN … TYPE json`; the two type changes use short
PostgreSQL statements in the same Tempest migration.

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
the wire decoder checks exact WIT records and variants without mapper coercion.
The shared Tempest discovery validator still checks the resulting adapter batch
before persistence. Revisit the codec if Tempest can validate exact WIT values,
including non-coercing numbers, tagged variants and opaque JSON.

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

To also run discovery and recovery acceptance, use `--with-discovery` with `psql`
and explicit `PGHOST`, `PGPORT`, `PGUSER`, and `PGPASSWORD` for a disposable
PostgreSQL 18 server. The driver creates a temporary database and restricted
role, uses the independently built SDK fixture first, and removes its database
and role on exit. It then installs a separate RPC peer to exercise boundaries
the published fixture does not expose:

| Interruption or control | Production boundary exercised |
| --- | --- |
| Before first batch | Kill the sandbox peer while its lifecycle call is outstanding. No observations or continuation are saved. |
| During transaction | A deferred PostgreSQL trigger blocks the real `COMMIT` after the writes; cancel that database statement. Neither Item nor continuation survives. |
| After commit, before receipt | The peer leaves the first reply unread. Observe acceptance from another SQL session, kill the peer, install an upgrade, and remove the original pin temporarily. Restoring it lets a fresh process resume at the exact saved position without producing another first batch. |
| After terminal acceptance | Kill the worker while it waits for the lifecycle reply, then reoffer the native delivery. Recovery completes from the run even without its installed pin. A separate peer attempts another commit after a terminal batch. |
| During invalidated execution | Revoke the worker's PostgreSQL claim while an immediate trigger holds the mutation before its final authority check. The writes roll back and a successor completes the run. |
| After acknowledged progress | Signal the worker during an active sandbox with a child process. Both exit, and a later Attempt resumes the acknowledged position. |
| Coverage and invalid callbacks | Exercise partial evidence, indeterminate evidence and baseline clearing; reject stale IDs, resource calls, invalid records and progress, oversized frames and batches, and lifecycle success with no terminal commit. |

Only the acceptance driver injects triggers, sends signals or advances a
disposable transport's visibility timestamp. The worker, sandbox and store are
the production code paths.
