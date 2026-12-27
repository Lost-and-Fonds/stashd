use super::*;

fn profile_fixture() -> Profile {
    Profile {
        format: 3,
        vault: "vault".into(),
        host: "machine".into(),
        mount: "observed-stack".into(),
        filesystem: "zfs".into(),
        zfs_identity: Some("pool-dataset-vdev-disk".into()),
        limits: PreparationLimits {
            entries: 64,
            charged_bytes: 1 << 30,
            minimum_free_bytes: FREE_HEADROOM,
            verifications: 1,
            retained_scopes: 512,
        },
    }
}

const NORMAL: Admission = Admission::Supported {
    operator_claim: None,
};

#[test]
fn optional_claims_do_not_change_normal_ownership_or_promote_proof() {
    let profile = profile_fixture();
    let claimed = Admission::Supported {
        operator_claim: Some("attested-abrupt-host-restart"),
    };
    let owner = profile.writer_identity(NORMAL);
    assert_eq!(NORMAL.durability(), claimed.durability());
    assert!(profile.owns_journal(claimed, &owner, SYNCHRONIZED));
    assert!(!profile.owns_journal(NORMAL, &profile.host, "attested-abrupt-host-restart"));
    assert!(profile.owns_journal(claimed, &profile.host, "attested-abrupt-host-restart"));
    assert!(!profile.owns_journal(claimed, &profile.host, "attested-power-loss"));
    let proof = profile.writer_identity(Admission::Proof);
    assert!(!profile.owns_journal(claimed, &proof, PROOF));
    assert!(!profile.owns_journal(Admission::Proof, &owner, SYNCHRONIZED));
}

#[test]
fn zfs_writer_tracks_stable_storage_not_volatile_mount_observations() {
    let mut profile = profile_fixture();
    let owner = profile.writer_identity(NORMAL);
    profile.mount = "updated-kernel".into();
    assert!(profile.owns_journal(NORMAL, &owner, SYNCHRONIZED));
    profile.zfs_identity = Some("replacement".into());
    assert!(!profile.owns_journal(NORMAL, &owner, SYNCHRONIZED));
    profile.zfs_identity = None;
    profile.filesystem = "ext4".into();
    let block_owner = profile.writer_identity(NORMAL);
    profile.mount = "replacement-block-mount".into();
    assert!(!profile.owns_journal(NORMAL, &block_owner, SYNCHRONIZED));
}
