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
    // sources and the engine contract sources, byte for byte. It last moved
    // when snapshot validation began accounting retained failure-record
    // bytes against the combined snapshot budget and `SpellforgeTape::fail`
    // began capping the diagnostic message/traceback it retains (both in
    // the hashed engine contract sources). Before that it moved when the
    // instruction budget became a non-catchable Rust-side counter,
    // allocation-limit pre-checks were added to the string/table stdlib, and
    // gcinfo/print/newproxy were stripped from the guest surface. Packages
    // built against the earlier runtime are deliberately not admitted.
    // Keep the conservative identity boundary: do not normalize source or admit
    // a previous ABI merely because some edits are behavior-preserving.
    assert_eq!(
        spellforge_vm_abi(),
        "spellforge-v1-sha256:11760fb54014286416b57aae995c811c26b889a9d03c54aa0e543dc757d5701a"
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
        "spellforge-v1-sha256:7cda8880939bc25f99b64e97751ff498504d37ab69433cddce773cd8c972819b"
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
