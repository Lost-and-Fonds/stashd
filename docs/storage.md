# Local storage capabilities

Qualification is per mounted path, under the same user, namespace and
container security profile as the worker. Filesystem brand alone is not a
support signal. Test with a disposable directory on each candidate mount.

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
| Btrfs | Full production process-crash, custody and Broadcast acceptance on Linux `7.2.11-arch1-1`; the syscall probe also passed. |
| tmpfs | Probe passed on the same kernel. Suitable for disposable input/output tests, not the authoritative durable Vault. |
| ext4 and XFS | Linux documents `O_TMPFILE`, `RENAME_NOREPLACE` and local `flock` for current implementations. Plausible supported capabilities; complete Stashd acceptance on dedicated ext4/XFS volumes has not run here. |
| OpenZFS | Linux support is version-sensitive (for example [OpenZFS #14301](https://github.com/openzfs/zfs/issues/14301)). No ZFS volume was available for an acceptance run. A Vault does not require linkable `O_TMPFILE`; a Broadcast destination does. Test each role on the intended dataset, with no nested dataset between staging and the canonical Object. |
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
