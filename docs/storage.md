# Local storage capabilities

Core checks support under the actual service user and mount namespace.
Filesystem brand alone is not a support signal. The role-specific capabilities
below are not the acquisition custody support matrix. Normal custody additionally
enforces a supported device/filesystem profile and tests the backend at startup.
Operator durability evidence is optional; see
[deployment limits and qualification](acquisition-cutover.md#deployment-limits-and-qualification).

| Role | Required behavior |
|---|---|
| Filesystem Input and Vault reader | Linux `openat2` (Linux 5.6+) allowed by seccomp, descriptor-relative no-symlink resolution, regular-file semantics and a stable mounted namespace. No dependence on `O_TMPFILE` for reading. |
| Vault writer | Reader prerequisites, readable `/proc/self/fd`, coherent local `flock` on the stable authority inode, `RENAME_NOREPLACE`, and same-mount atomic rename for the private first Object into the canonical layout. Journal staging and its final bucket also share a mount. Do not mount separate filesystems under the Vault or bind aliased roots into different roles. |
| Filesystem Broadcast | Reader prerequisites, coherent local destination `flock`, linkable `O_TMPFILE` and non-replacing `linkat` through `/proc/self/fd` on the final parent. The worker does not publish a named partial file or silently downgrade publication. A different mounted parent must independently have the capabilities. |
| Plugin staging | A private writable host temp filesystem with sufficient space. The sandbox does not see that filesystem or the Vault. Anonymous staging is temporary; acknowledged custody lives in the Vault. |

Capabilities assume cooperating local writers and stable, administratively
isolated mount trees. A read-only mount is not a writer. Neither a
capability probe nor atomic rename proves power-loss persistence, whole-tree
atomic Broadcast, or hostile-writer safety.

| Environment | Evidence and scope |
|---|---|
| Btrfs | Process-crash, custody and Broadcast acceptance on Linux `7.2.11-arch1-1`; the syscall probe also passed. This is experimental evidence, without abrupt-host-restart or power-loss qualification. |
| tmpfs | Probe passed on the same kernel. Suitable for disposable input/output tests, not the authoritative durable Vault. |
| ext4 and XFS | Linux documents `O_TMPFILE`, `RENAME_NOREPLACE` and local `flock` for current implementations. Plausible supported capabilities; complete Stashd acceptance on dedicated ext4/XFS volumes has not run here. |
| ext4 loop volume in hosted CI | The [acquisition gates](acquisition-ci.md) use a disposable 8 GiB ext4 loop volume with an explicit fault-build opt-in. This is process/fault proof, not qualification of a dedicated ext4 device or permission for normal custody on loop storage. |
| OpenZFS | [Experimental local OpenZFS](#experimental-local-openzfs) on one SATA HDD is supported for normal custody. Linux capabilities are version-sensitive ([OpenZFS #14301](https://github.com/openzfs/zfs/issues/14301)). A Vault does not require linkable `O_TMPFILE`; a Broadcast destination does. Test each role separately. |
| Containers and OverlayFS | Syscall probe passed in one rootless Podman OverlayFS writable layer. Bind mounts follow the volume's actual filesystem. An overlay upper layer can disappear with the container; use persistent volumes for deployed Vaults and retained Broadcast destinations. Different upper/lower pairs, FUSE overlay, seccomp and procfs policies are unqualified. |
| NFS, SMB/CIFS and other network mounts | Unsupported for Vault or Broadcast writes. Shared `flock`/rename visibility, lease loss and unfenced remote writers need independent guarantees; successful local syscalls alone do not qualify a remote filesystem. `O_TMPFILE`/linkability may also be absent. Input reads have no remote snapshot or failover guarantee. |

Reproduce the syscall probe as the worker user on an unused directory:

```sh
cc -Wall -Wextra -Werror -O2 tests/storage_capabilities.c -o .local/storage-capabilities
.local/storage-capabilities .local
.local/storage-capabilities /tmp/opencode
# With a statically linked probe (-static) and a cached Alpine image:
podman run --rm --pull=never --network none \
  -v "$PWD/.local/storage-capabilities:/storage-capabilities:ro" \
  docker.io/library/alpine:latest /storage-capabilities /
```

The probe observes no-symlink resolution, exclusion across independent file
descriptions, a non-replacing directory rename and the final inode identity.
Run the application publication, transaction and Broadcast suites for any
new supported deployment. See Linux
[`open(2)`](https://man7.org/linux/man-pages/man2/open.2.html),
[`openat2(2)`](https://man7.org/linux/man-pages/man2/openat2.2.html),
[`rename(2)`](https://man7.org/linux/man-pages/man2/rename.2.html) and
[`flock(2)`](https://man7.org/linux/man-pages/man2/flock.2.html).

## Experimental local OpenZFS

For normal use, create a dedicated, native, writable Linux OpenZFS 2.4
filesystem using the NAS management interface. Keep the Vault outside all
shares, legacy volumes and database paths. Do not expose nested mounts below
the Vault. Use a stable service identity, private writable Vault and an
already durable parent. Run `vault:init` once for a new Vault, inspect with
`custody:capabilities`, then run `custody:serve` in that same namespace.
Wait for `synchronized-local` readiness. No operator crash test is needed.
The separate PCIe NVMe block-filesystem profile remains unchanged.

The [support policy](../src/records_and_archives/custody/storage/zfs.rs)
is intentionally narrow. It requires a single healthy normal
disk leaf, direct PCI AHCI/ATA rotational storage, partition 1, 512/4096-byte
sectors, write-back cache, `ashift=12`, no additional device classes, no
multi-host mode and `failmode=continue`. Both pool and leaf ashift are checked.
The writer binds host, pool/dataset/vdev GUIDs and disk WWID. The full
mount profile also includes kernel/module, controller path, model, firmware,
partition extent and cache observations; a kernel update alone does not change
journal ownership. Use case-sensitive POSIX ACLs, no normalization, 128 KiB
records, LZ4, atime off, checksum on, redundant metadata all, hidden snapshot
directory, one copy, no clone, encryption, deduplication or ZFS shares. Keep
replay and flushes enabled. Set `sync=always` and `logbias=latency` on the
**dedicated Vault dataset**, not the whole pool. `sync=standard` normally
honours explicit syncs; excluding it is a support boundary, not a finding of
data loss. `sync=disabled`
can defeat the application barriers. See [OpenZFS properties](https://openzfs.github.io/openzfs-docs/man/master/7/zfsprops.7.html).

A trusted `/usr/bin/timeout`, `/usr/sbin/zfs` and
`/usr/sbin/zpool`, visible `/sys`, `/proc`, device metadata and permission for
read-only queries are required. Do not grant pool administration or expose
management devices to plugins. Delegate neither raw disk access nor ZFS
configuration. Keep the dataset and pool configuration stable while serving;
quiesce before maintenance. Check NAS middleware shares and effective ACLs,
not just ZFS share properties. A single disk offers no redundancy. Keep
independent backups.

### Developer evidence, not installation requirements

Use a fresh 0700 scratch directory as a non-root user in an isolated test
system. Build into separate destinations:

```sh
cargo build --locked --no-default-features --bin stashd-core --target-dir target/normal
cargo build --locked --features custody-fault-injection --bin stashd-core --target-dir target/proof
python3 -B tests/supported_custody.py target/normal/debug/stashd-core "$SCRATCH"
python3 -B tests/zfs_custody_acceptance.py --disposable-directory "$SCRATCH" \
  --binary target/normal/debug/stashd-core --fault-binary target/proof/debug/stashd-core
```

These tests cover ordinary startup and restart, proof separation, ordering,
process and simulated sync failures, quarantine and first-Asset publication.
The normal build also preserved a synthetic Filesystem Input on a TrueNAS
OpenZFS 2.4.3 dataset. Following a source change, orderly restart of the
isolated authority and database replayed six decisions in two scopes. The
original and updated Asset exports matched their respective source bytes. This was not a host restart. Separately, an unprivileged Linux
6.18.71 / OpenZFS 2.4.5 guest on a virtual SATA disk passed the syscall probe.
An outside observer stopped that **VM**, reimported the pool on a new boot and
checked the recovered receipt, decision chain, exact bytes, continuation and
old-grant fencing. A staged decision was absent; an installed decision (without
a reply), a pre-reply decision and an acknowledged decision survived. Before
the directory barrier either complete prefix can be legal; this observation
is not a promise.

A further acknowledged cut retained a copy of the unimported disk. On a
read-only import of that copy, only activation was visible. Offline `zdb -iiii`
showed intent-log renames for decision 2 and that scope's head. Normal import
of the other copy recovered both decisions with the exact externally observed
receipt and bytes. This distinguishes a replay exercise from a run in which
the complete journal had already reached a committed transaction group. It
does not simulate loss of the physical drive's volatile cache.

Separate first-Asset cuts at staged content, version rename,
root sidecar rename, object rename and observed success showed no exposed
partial v1; the exported bytes matched after recovery or retry. These checks
do not establish multi-object transaction recovery or physical durability.

The probe samples administrative state around requests and latches uncertainty
on observed drift. It cannot fence concurrent administrators, detect a property
changed and restored between samples, prove the active vdev from a path alone,
exclude external TrueNAS shares from dataset properties alone, or prove that a
controller honours flushes. In a separate guest, injected dropped writes
stalled acceptance without an observed ACK. ZFS still said ONLINE despite
write errors; counters cleared on reimport. Monitor NAS alerts independently.
After an I/O failure, stop admission, investigate the device and reconcile
journal and content before resuming. No claim of bounded response to hung I/O,
physical power-loss testing or recovery from rollback is implied.

### Synchronous OCFL publication profile (28 December 2026 NZDT)

The [live sample](acquisition-v020.md) reported 8,192 bytes per write at 154,903 bytes/s. In `Publication::write_snapshot`, erasing a `File` behind `Box<dyn Read>` prevented Rust's Linux file-to-file `io::copy` specialization. With `sync=always` the resulting small writes are individually synchronous even without a userspace `fsync` per write. Keeping concrete Files permits kernel offload; generated records use `write_all`. Other filesystems may fall back to buffered copying. We did not change synchronization, no-clobber publication, manifest reuse or post-copy digest verification.

Reproduce with `python3 -B tests/publication_profile.py /absolute/normal/stashd-core /private/disposable` as a non-root service user on supported storage. This creates fresh Vaults and deterministic pseudo-random bytes; it times only the settled progressive `publish` request through its reply, independently checks both inventories and payload fixity, replays publication and checks release. Use a separate `--samples 1` under `strace -f -y -s 0 -e trace=write,writev,sendfile,copy_file_range,fsync,fdatasync,syncfs,rename,renameat2` on `custody:serve` (include all threads; do not time the traced run). Identify the target by its `content/component-…` path.

Matched release builds (Rust 1.100.1), identical disposable disk images, no network, 3 vCPU/3 GiB KVM, AHCI `cache=none`, Linux 6.18.71, OpenZFS 2.4.5, ashift 12, 128 KiB records, LZ4, latency bias and `sync=always`. One 77,732,584-byte synthetic component per fresh Vault:

| Core | Untraced publication seconds (three samples) | Component trace |
| --- | --- | --- |
| `179bd9e` | 19.985, 20.680, 22.995 | 9,488 × 8,192 + 6,888 bytes via `write` |
| Same source with concrete File copy | 1.762, 1.781, 1.856 | one 77,732,584-byte `copy_file_range` plus EOF |

Both traces showed a separate single data-bearing `copy_file_range` to `custody-0`, 61 `fsync`, 16 `syncfs`, 24 `renameat2` across the authority lifetime. Median improved 11.6× **in this VM**, not a prediction for the live HDD or evidence of physical durability. A kernel copy can still do internal I/O. Neither download nor export latency is measured here.

#### Isolated physical-storage comparison (28 December 2026 NZDT)

The same harness ran on a single rotational SATA disk, OpenZFS 2.4.3,
128 KiB records, LZ4, latency bias and `sync=always`. Each invocation used
`--samples 1` with the same 77,732,584-byte synthetic payload in a fresh
private Vault, separate from the archive and without database or network
access. Both normal binaries ran under the same 80% CPU and 640 MiB limits.
No pool or dataset properties changed.

| Installed Core | Publication seconds |
| --- | --- |
| Previous `baa65bd` | 727.131 |
| Integrated `029b658`, including `d937897` | 8.911, 11.005, 12.339 |

All four runs passed receipt digest, replay, inventory, payload and release
checks. The previous run took **66.1× as long as the new median**. This is
one baseline sample versus three later samples, not a controlled estimate
of variance or attribution to one commit. Cache state and competing disk
activity were not controlled. The matched VM traces above isolate the copy
change. These are publication times, not total ingestion, PHP comparisons
or physical fault tests.

## Plugin deployment capacity

For the bounded single-host profile, set `STASHD_PLUGIN_CGROUP` in **every**
Core launcher/worker for the deployment to the same dedicated cgroup v2
directory. All must be under an ancestor delegated to their service user.
Use separate sibling subgroups for Core's own processes and for plugins.
Enable `+cpu +memory +pids` in both the delegated ancestor and the plugin
directory, with no host processes in those two internal nodes. Give the
plugin directory finite `cpu.max`, `memory.max` and `pids.max`. Create one
empty leaf cgroup named `sha256(exact UTF-8 plugin ID)` for each allowed
plugin, with its own finite limits. Revisions of a plugin share that leaf.
For example, compute a directory name with
`printf '%s' minimal-input | sha256sum`. Quiesce these launchers before moving,
recreating, or changing the policy of the delegated hierarchy.

Core enters the launcher into the leaf before Bubblewrap runs. The kernel
accounts for descendants and enforces both leaf and parent limits. A plugin
runs at most one invocation at a time in this profile. Before starting
another, Core observes the populated leaves under a shared kernel lock and
reserves their declared memory and task ceilings against the parent. A
worker death cannot make a still-populated leaf available. CPU is throttled
by the kernel; this configuration does not allocate storage, I/O or network
budgets or adjust to host pressure. It is scoped to this host and to processes
using this configuration; unset is the development profile with only the
existing invocation-local limits. The Core host/worker pool itself still
needs its own deployment budget.

Independent kernel and durable Operations test, in a new disposable service:

```sh
systemd-run --user --unit "stashd-capacity-$RANDOM" --wait --pipe --collect \
  --property=Delegate=yes --property=DelegateSubgroup=supervisor \
  --property=WorkingDirectory="$PWD" \
  /usr/bin/python3 -B tests/plugin_capacity_acceptance.py
```

## Plugin HTTP grants

Plugins have no direct network access. Set `STASHD_PLUGIN_HTTP_GRANTS` to an
absolute, private service-account directory outside the sandbox's runtime
mounts and the plugin package tree. For each authorized Input
revision and component, create `<revision>/<component>/http.json`, mode
`0600`, owned by the Core service account:

```json
{
  "origin": "https://provider.example",
  "address": "192.0.2.24",
  "credential": {"slot": "session", "id": "opaque-credential-reference"}
}
```

Use the literal address the operator wants Core to connect to. TLS still
verifies the DNS name. Optional `ca_pem` replaces system roots with one
explicit CA certificate. Plain HTTP is limited to anonymous requests to an
explicitly configured loopback address. The primary grant is one exact origin
(scheme, DNS name and port) per revision and component across that
component's Inputs. An unset or absent policy grants no HTTP requests.

For HTTPS v0.20 Inputs without a bearer binding, an optional `downloads` object maps
up to 16 additional exact HTTPS origins to literal addresses, for example
`"downloads": {"https://cdn.example": "192.0.2.25"}`. Core permits only
bodyless GET without plugin headers to these origins during progressive
Acquisition. They share the primary CA policy and transfer budget. A returned
URL does not grant its own origin, redirect following or DNS lookup. A new
origin or address requires an explicit operator grant; do not grant wildcard
names. No change to helper or guest network isolation is involved.

For progressive Acquisition only, `"helper_http": ["tool"]` additionally
opts an already approved `STASHD_PLUGIN_HELPERS` executable into anonymous
HTTPS mediation for this exact package revision/component. Approval covers
**all arguments** the package supplies to that tool (including interpreter
scripts); review the package and host runtime first. This alone grants no
credentials, raw network socket or DNS access. A private connected `STASHD_HTTP_FD` carries
at most 128 sequential GET/POST requests per helper. Core rechecks the grant,
charges the same invocation transfer budget, observes the actual origin's
cooldown and spools under custody capacity. On secondary origins only, a
helper GET may also supply one numeric `Range: bytes=start-end` (end optional).
No other secondary headers. Helper responses exclude Set-Cookie. The helper
and guest remain in separate offline namespaces. Removing the grant denies
subsequent dispatches; cancel work to stop an in-flight transfer.

This is a Core runtime adapter, not a new plugin RPC method. Frames start
with a big-endian u32 JSON byte count. Request JSON (≤64 KiB) contains
`method`, `url`, `headers` (≤64 string pairs), and `length` followed by
that many raw body bytes (POST only, ≤1 MiB). Reply JSON contains `status`,
`headers` and `length` followed by exactly that many bytes, or just `error`
(`denied`, `rate-limited`, `unavailable`, or for session helpers
`credential-denied` / `credential-unavailable`). Malformed frames fail the channel.

A runtime that reserves a sparse virtual arena may need more than the default
512 MiB per-process address space even for a small workload. Only for that
reviewed command, set `"sparse_memory_filter": {"program":"tool",
"args":["extract"]}` in the same private policy. This is opt-in for one
exact `helper_http` command, including its full nonempty argument vector;
Core rechecks the policy at launch. It grants neither credentials nor network
access. A filter without a reservation writer can then reserve up to 64 GiB
of **virtual address space** per process, with a 512 MiB data-segment limit.
This is not 64 GiB of RAM: Linux `RLIMIT_DATA` does not cover every mapping,
so finite cgroup `memory.max` remains the aggregate memory boundary. CPU,
process, file, descriptor and namespace limits are unchanged. Guest processes,
writer helpers and other commands retain the 512 MiB address-space limit.

For a **trusted filter only**, an additional `http.json` member may bind one
optional manifest slot to one exact helper command. For example:

```json
"helper_credential": {
  "slot": "session", "id": "opaque-reference", "program": "tool",
  "args": ["extract"], "environment": "STASHD_CREDENTIAL_SESSION"
}
```

Use this only with `helper_http` for that executable, **without** a bearer
`credential`. Store the nonempty UTF-8 value (no NUL, ≤32 KiB) in a
service-owned private `<revision>/<component>/<slot>.helper` file (0600).
Prefer a private temporary filesystem and remove it after use. Do not put
secret values in the policy, plugin store, invocation options or tool arguments.
This grant covers every Input on that revision/component. Isolate the worker
and grant root if only one Input should receive it.

Only Acquisition sees the slot and opaque reference. A helper request must
match the program, entire argument vector, reference and exact environment
name (`STASHD_CREDENTIAL_` plus uppercase ASCII, digits or underscores, 96
characters total at most), without a transferred writer. Core rechecks the
grant and file at launch, passes the value over the supervisor socket and
sets it in the tool's environment only. **Trust the exact executable, script,
dependencies and their descendants with the secret**: they can read it and
could disclose it via output or requests. The sandbox is not redaction.
Only this broker channel can send Cookie and Authorization headers to the
primary HTTPS origin; it cannot access secondary origins, even without
headers. Other helpers and guest requests stay anonymous. Each dispatch
rechecks the policy and current file against the launch value. Remove the
policy and cancel work to revoke; replacing the file invalidates subsequent
requests from the old session but cannot recall delivered data or prevent
an in-flight request. No automatic fallback or session write-back.

For v0.20 **complete discovery only**, an optional `complete_key` in `http.json`
selects a separate exact HTTPS origin instead of the primary. Example:

```json
"complete_key": {
  "origin": "https://api.example.org", "address": "192.0.2.1",
  "header": "x-service-key", "binding": {"slot": "listing", "id": "catalogue"}
}
```

Use an optional declared slot, distinct from any helper slot. No bearer may be
configured alongside it. Install the private `<slot>.token` as the service user
(mode 0600, ≤4096 bytes, printable non-whitespace ASCII with optional trailing
newline). Only GET without body or guest headers, with the exact reference and
origin, is permitted. Core adds the sensitive `x-…-key` header, not a query
parameter. It checks policy and file on each dispatch. Rotation/removal fails
closed; bind a new invocation to the new value. Resolve, refresh, acquisition,
helpers and download origins do not receive this key. The separate API origin
has its own cooldown and shares the configured trust roots. A missing token is
not a request for anonymous fallback.

Omit all bindings for anonymous access. For a bearer credential, the
component must declare the named slot in its manifest. Store the current
token in `<revision>/<component>/<slot>.token`, mode `0600`, and replace it
atomically to rotate. Core sends only the reference to the plugin and only
sends the token to the configured HTTPS origin. Use a trusted endpoint; it
controls its responses. Removing the token makes it unavailable for the next
request; removing or changing the policy revokes existing invocations'
ability to make subsequent requests. Dispatched requests may already have
taken effect at the endpoint. A credentialless routing probe accesses neither
policy nor credentials. Raw access is denied. A missing required binding
prevents resolve, discover, or acquire from starting.

Core follows zero redirects and returns the 3xx response for the plugin to
inspect. Any subsequent request is checked independently. Ambient proxies,
automatic retries, CONNECT, plugin-supplied credentials and hop-by-hop
framing overrides are disabled. The read timeout is 10 seconds. The total
request deadline is 10 seconds outside progressive Acquisition and 30 minutes
inside it, also bounded by the invocation deadline. The default 16 MiB
cumulative HTTP body allowance includes uploaded and downloaded bytes.
A v0.20 grant may set `maximum_transfer_bytes` for larger Acquisition responses. Bounded uploads are
buffered in Core; downloaded data is spooled to anonymous temporary files
before the plugin receives its stream.

For worker-run Discovery and Acquisition, HTTP 429 sets a shared PostgreSQL
cooldown keyed by the exact origin. Core accepts a delay in seconds or an
HTTP date, falls back to 30 seconds, and bounds the delay to 1 second–24
hours. A later decision cannot shorten an existing cooldown. The worker
checks the primary origin before starting the sandbox and the actual
request origin before each HTTP dispatch. A retryable
`rate-limited` result backed by this HTTP evidence waits on the same Demand
without consuming a failure; an already-accepted terminal Discovery or
sealed acquisition can settle without network access. Standalone Resolve
reports the typed HTTP error without using the durable worker circuit. Calls
already in flight may finish; other origins still progress. Jobs not yet
observed by the circuit may incur one inexpensive deferral Attempt.
