//! Experimental Linux OpenZFS support: one local AHCI disk, native dataset,
//! synchronous writes, flushes and replay. No pool administration.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::Command;

use laravel::{Error, Result};
use serde_json::Value;

fn unsupported() -> Error {
    Error::msg("Unsupported custody mount: incomplete or unsafe local ZFS profile")
}

fn zfs_output(program: &str, args: &[&str]) -> Result<String> {
    let result = Command::new("/usr/bin/timeout")
        .env_clear()
        .env("LC_ALL", "C")
        .args(["-k", "1", "3", program])
        .args(args)
        .output()?;
    if !result.status.success() || !result.stderr.is_empty() || result.stdout.len() > 65536 {
        return Err(unsupported());
    }
    Ok(String::from_utf8(result.stdout)?)
}

fn guid(value: &str) -> Result<u64> {
    value
        .parse()
        .ok()
        .filter(|v| *v != 0)
        .ok_or_else(unsupported)
}

fn properties(program: &str, target: &[&str], expected: &[(&str, &str)]) -> Result<u64> {
    let mut required: BTreeMap<_, _> = expected.iter().copied().collect();
    let fields = required
        .keys()
        .copied()
        .chain(["guid"])
        .collect::<Vec<_>>()
        .join(",");
    let mut args = vec!["get", "-Hpo", "property,value", &fields];
    args.extend_from_slice(target);
    let output = zfs_output(program, &args)?;
    let mut id = None;
    for line in output.lines() {
        let (key, value) = line.split_once('\t').ok_or_else(unsupported)?;
        if key == "guid" && id.is_none() {
            id = Some(guid(value)?);
        } else if required.remove(key) != Some(value) {
            return Err(Error::msg(format!("Unexpected ZFS property: {key}")));
        }
    }
    id.filter(|_| required.is_empty()).ok_or_else(unsupported)
}

fn only(nodes: &Value) -> Result<&Value> {
    let map = nodes
        .as_object()
        .filter(|map| map.len() == 1)
        .ok_or_else(unsupported)?;
    map.values().next().ok_or_else(unsupported)
}

fn topology<'a>(status: &'a Value, pool: &str, pool_id: u64) -> Result<(u64, &'a str)> {
    let root = only(&status["pools"])?;
    let tree = only(&root["vdevs"])?;
    let disk = only(&tree["vdevs"])?;
    let id = |v: &Value| guid(v.as_str().ok_or_else(unsupported)?);
    if status["output_version"]["command"] != "zpool status"
        || status["output_version"]["vers_major"] != 0
        || status["output_version"]["vers_minor"] != 1
        || root["name"] != pool
        || tree["name"] != pool
        || root["state"] != "ONLINE"
        || root["error_count"] != "0"
        || id(&root["pool_guid"])? != pool_id
        || id(&tree["guid"])? != pool_id
        || tree["vdev_type"] != "root"
        || disk["vdev_type"] != "disk"
        || disk.get("vdevs").is_some()
        || [tree, disk].iter().any(|node| {
            [
                "logs", "special", "dedup", "l2cache", "cache", "spares", "children",
            ]
            .iter()
            .any(|k| node.get(k).is_some())
        })
        || root.as_object().ok_or_else(unsupported)?.keys().any(|k| {
            !matches!(
                k.as_str(),
                "name"
                    | "state"
                    | "pool_guid"
                    | "txg"
                    | "spa_version"
                    | "zpl_version"
                    | "vdevs"
                    | "error_count"
                    | "scan_stats"
            )
        })
        || [tree, disk].iter().any(|v| {
            v["class"] != "normal"
                || v["state"] != "ONLINE"
                || ["read_errors", "write_errors", "checksum_errors"]
                    .iter()
                    .any(|key| v[key] != "0")
        })
    {
        return Err(unsupported());
    }
    Ok((
        id(&disk["guid"])?,
        disk["path"].as_str().ok_or_else(unsupported)?,
    ))
}

fn read(path: &Path, name: &str) -> Result<String> {
    let text = fs::read_to_string(path.join(name))?;
    if text.trim().is_empty() {
        return Err(unsupported());
    }
    Ok(text.trim().to_owned())
}

fn sata(path: &str) -> Result<(String, String)> {
    let node = Path::new(path).canonicalize()?;
    let dev = node.metadata()?;
    if !node.starts_with("/dev") || !dev.file_type().is_block_device() {
        return Err(unsupported());
    }
    let part = Path::new("/sys/dev/block")
        .join(format!(
            "{}:{}",
            rustix::fs::major(dev.rdev()),
            rustix::fs::minor(dev.rdev())
        ))
        .canonicalize()?;
    let disk = part.parent().ok_or_else(unsupported)?;
    let port = disk
        .ancestors()
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .and_then(|s| s.strip_prefix("ata"))
                .is_some_and(|n| n.parse::<u32>().is_ok())
        })
        .ok_or_else(unsupported)?;
    let controller = port.parent().ok_or_else(unsupported)?;
    let wwid = read(disk, "device/wwid")?;
    if controller.join("subsystem").canonicalize()? != Path::new("/sys/bus/pci")
        || read(controller, "class")? != "0x010601"
        || read(&part, "partition")? != "1"
        || read(disk, "device/vendor")? != "ATA"
        || !wwid.strip_prefix("naa.").is_some_and(|id| {
            id.len() == 16 && id.bytes().all(|c| c.is_ascii_hexdigit()) && id != "0000000000000000"
        })
        || read(disk, "queue/rotational")? != "1"
        || read(disk, "queue/logical_block_size")? != "512"
        || read(disk, "queue/physical_block_size")? != "4096"
        || read(disk, "queue/write_cache")? != "write back"
        || read(disk, "ro")? != "0"
        || fs::read_dir(disk.join("slaves"))?.next().is_some()
    {
        return Err(unsupported());
    }
    let observed = serde_json::to_string(&(
        port,
        read(controller, "vendor")?,
        read(controller, "device")?,
        &wwid,
        read(disk, "device/model")?,
        read(disk, "device/rev")?,
        read(disk, "queue/fua")?,
        read(&part, "start")?,
        read(&part, "size")?,
    ))?;
    Ok((wwid, observed))
}

pub(super) struct Stack {
    pub(super) identity: String,
    pub(super) observations: String,
}

pub(super) fn inspect(dataset: &str, mount: &str, vault: &File) -> Result<Stack> {
    let (pool, _) = dataset.split_once('/').ok_or_else(unsupported)?;
    if !pool.starts_with(|c: char| c.is_ascii_alphabetic())
        || !dataset.split('/').all(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        })
        || !mount.starts_with('/')
        || mount.contains('\\')
        || fs::metadata(mount)?.dev() != vault.metadata()?.dev()
    {
        return Err(unsupported());
    }
    let module = Path::new("/sys/module/zfs");
    let version = read(module, "version")?;
    if !version.starts_with("2.4.")
        || read(module, "parameters/zfs_nocacheflush")? != "0"
        || read(module, "parameters/zil_replay_disable")? != "0"
    {
        return Err(unsupported());
    }
    let pool_id = properties(
        "/usr/sbin/zpool",
        &[pool],
        &[
            ("health", "ONLINE"),
            ("readonly", "off"),
            ("multihost", "off"),
            ("failmode", "continue"),
            ("ashift", "12"),
        ],
    )?;
    let dataset_id = properties(
        "/usr/sbin/zfs",
        &[dataset],
        &[
            ("type", "filesystem"),
            ("mounted", "yes"),
            ("canmount", "on"),
            ("sharenfs", "off"),
            ("sharesmb", "off"),
            ("mountpoint", mount),
            ("readonly", "off"),
            ("sync", "always"),
            ("logbias", "latency"),
            ("casesensitivity", "sensitive"),
            ("normalization", "none"),
            ("acltype", "posix"),
            ("encryption", "off"),
            ("origin", "-"),
            ("checksum", "on"),
            ("redundant_metadata", "all"),
            ("snapdir", "hidden"),
            ("dedup", "off"),
            ("recordsize", "131072"),
            ("copies", "1"),
            ("compression", "lz4"),
            ("atime", "off"),
        ],
    )?;
    let status = serde_json::from_str(&zfs_output("/usr/sbin/zpool", &["status", "-j", pool])?)?;
    let (vdev, path) = topology(&status, pool, pool_id)?;
    // Pool ashift is a default; verify the actual leaf selected by GUID.
    if properties(
        "/usr/sbin/zpool",
        &[pool, &vdev.to_string()],
        &[
            ("ashift", "12"),
            ("path", path),
            // Linux queue/rotational is checked on the resolved disk above.
            // Upstream OpenZFS lacks the TrueNAS-only rotational property.
            ("removing", "off"),
            ("allocating", "on"),
            ("numchildren", "0"),
        ],
    )? != vdev
    {
        return Err(unsupported());
    }
    let (wwid, device) = sata(path)?;
    let identity = super::digest(&serde_json::to_vec(&(
        "zfs-v1", pool_id, dataset_id, vdev, wwid,
    ))?);
    let observations = serde_json::to_string(&(
        &identity,
        device,
        version,
        read(Path::new("/proc/sys/kernel"), "osrelease")?,
    ))?;
    Ok(Stack {
        identity,
        observations,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        let mut disk = json!({"vdev_type":"disk", "state":"ONLINE", "class":"normal", "guid":"12",
            "path":"/dev/sda1", "read_errors":"0", "write_errors":"0", "checksum_errors":"0"});
        let leaf = disk.clone();
        disk["name"] = json!("lab");
        disk["vdev_type"] = json!("root");
        disk["guid"] = json!("11");
        disk["vdevs"] = json!({"sda":leaf});
        json!({"output_version":{"command":"zpool status","vers_major":0,"vers_minor":1},
            "pools":{"lab":{"name":"lab", "state":"ONLINE", "pool_guid":"11", "error_count":"0", "vdevs":{"lab":disk}}}})
    }

    #[test]
    fn requires_the_selected_pool_and_one_healthy_normal_disk() {
        let status = sample();
        assert_eq!(topology(&status, "lab", 11).unwrap(), (12, "/dev/sda1"));
        assert!(topology(&status, "lab", 12).is_err());
        assert!(topology(&status, "other", 11).is_err());
        for (path, value) in [
            ("/output_version/vers_minor", json!(2)),
            ("/pools/lab/error_count", json!("1")),
            ("/pools/lab/vdevs/lab/guid", json!("22")),
            ("/pools/lab/vdevs/lab/vdevs/sda/guid", json!("0")),
            ("/pools/lab/vdevs/lab/vdevs/sda/path", Value::Null),
            ("/pools/lab/vdevs/lab/vdevs/sda/class", json!("log")),
            ("/pools/lab/vdevs/lab/vdevs/sda/state", json!("DEGRADED")),
            ("/pools/lab/vdevs/lab/vdevs/sda/vdev_type", json!("file")),
            ("/pools/lab/vdevs/lab/vdevs/sda/write_errors", json!("1")),
        ] {
            let mut changed = status.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(topology(&changed, "lab", 11).is_err(), "{path}");
        }
    }

    #[test]
    fn rejects_auxiliary_classes_and_nested_or_multiple_devices() {
        for path in [
            "/pools/lab",
            "/pools/lab/vdevs/lab",
            "/pools/lab/vdevs/lab/vdevs",
            "/pools/lab/vdevs/lab/vdevs/sda",
        ] {
            let mut status = sample();
            let field = if path.ends_with("sda") {
                "vdevs"
            } else {
                "spares"
            };
            status.pointer_mut(path).unwrap()[field] = json!({"other":{}});
            assert!(topology(&status, "lab", 11).is_err(), "{path}");
        }
    }
}
