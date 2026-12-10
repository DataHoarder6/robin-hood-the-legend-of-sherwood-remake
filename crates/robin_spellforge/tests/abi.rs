use robin_script_types::spellforge::{
    SPELLFORGE_CONTRACT_VERSION, SpellforgeGuestErrorKind, SpellforgePackage, SpellforgeScriptMode,
};
use robin_spellforge::{compute_package_sha256, spellforge_vm_abi, validate_package};
use std::collections::BTreeMap;

#[cfg(target_arch = "wasm32")]
use wasm_bindgen_test::wasm_bindgen_test;

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn executable_abi_digest_is_stable() {
    // The pinned identity covers the vendored interpreter, this crate's runtime
    // sources and the engine contract sources, byte for byte. It last moved when
    // the harness-only `HarnessMarkMissionWon` native left the shipping registry:
    // its dispatch is now test-only, and the harness wins through the replicated
    // `HarnessScriptedWin` command. Packages built against the earlier registry
    // are deliberately not admitted. It then moved again for the exhaustive
    // `StateHash` impl rewrites in the engine contract sources (byte churn
    // only, no registry or signature change).
    // Keep the conservative identity boundary: do not normalize source or admit
    // a previous ABI merely because some edits are behavior-preserving.
    assert_eq!(
        spellforge_vm_abi(),
        "spellforge-v1-sha256:a144d92fc0ee37a2d2db1e57aa54a96eaa8a03f4edc0857f77c29144bf517286"
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn previous_source_identity_is_not_admitted_after_package_roundtrip() {
    let mut package = SpellforgePackage {
        contract_version: SPELLFORGE_CONTRACT_VERSION,
        vm_abi: spellforge_vm_abi().to_owned(),
        script_mode: SpellforgeScriptMode::Replace,
        entrypoint: "mission.lua".to_owned(),
        files: BTreeMap::from([("mission.lua".to_owned(), b"return 0".to_vec())]),
        sha256: [0; 32],
    };
    package.sha256 = compute_package_sha256(&package);
    validate_package(&package).expect("current executable identity is admitted");
    let current_hash = package.sha256;

    package.vm_abi =
        "spellforge-v1-sha256:7cb17f3b7f38be6b3d24ee25422676878e65c6f44d1d26c0396b113ec3c7e4b5"
            .to_owned();
    package.sha256 = compute_package_sha256(&package);
    assert_ne!(
        package.sha256, current_hash,
        "ABI remains part of package identity"
    );
    package
        .validate_wire()
        .expect("old package is internally consistent");
    let decoded: SpellforgePackage =
        serde_json::from_slice(&serde_json::to_vec(&package).unwrap()).unwrap();
    assert_eq!(
        decoded, package,
        "decoding must retain the exact declared ABI"
    );
    let error = validate_package(&decoded).expect_err("old executable identity stays incompatible");
    assert_eq!(error.kind, SpellforgeGuestErrorKind::Compatibility);
    assert!(error.message.contains("unsupported Spellforge VM ABI"));
    assert!(error.message.contains(&package.vm_abi));
    assert!(error.message.contains(spellforge_vm_abi()));
}
