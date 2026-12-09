# Supply chain

`deny.toml` is the enforced policy: `cargo deny check` runs advisories, bans,
licenses and sources over the whole locked graph in the CI `Supply chain` job
(`.github/workflows/rust-quality.yml`). Its `[advisories] ignore` list is the
accepted-risk register; every entry names the update that retires it.

This document is the provenance half: one ledger row for every dependency that
does not come from crates.io. A fork without an exit criterion is debt with no
owner, so a new fork or vendored tree needs a row here before it lands.

| Dependency | Pinned source | Base | In-tree patch | Upstream reference | Exit criterion |
| --- | --- | --- | --- | --- | --- |
| `bitcode` (and `bitcode_derive`) | `phiresky/bitcode` @ `59051e886ff8cd24bfc63ef0cef6321372829604` | `SoftbearStudios/bitcode` @ `7ae88076943b74151e99713f33635ac5a5d4f4bf` (0.6.9) | Adds `decode_with_limit`, a cumulative per-thread decode budget; encoding is unchanged and the derive source is identical to the base. Record: `LOCAL_CHANGES.md` in the fork. | [SoftbearStudios/bitcode#52](https://github.com/SoftbearStudios/bitcode/issues/52) | Upstream ships an equivalent decode limit; drop the fork and re-check the frozen datadir v18 and mission v9 contracts. |
| `wgpu-hal` | `phiresky/wgpu-hal` @ `1418048934ce0cfc00ce45c92de8a685d098cae7` | crates.io `wgpu-hal 30.0.1` | Vulkan presentation hooks: backport of [gfx-rs/wgpu#9847](https://github.com/gfx-rs/wgpu/pull/9847) (commit `5430e2d2f3711516cd942628623feb364e0c02f6`), `Surface::set_swapchain_create_flags`, and optional `VK_KHR_get_surface_capabilities2`. Record: `ROBIN_PATCHES.md` in the fork. | [gfx-rs/wgpu#2869](https://github.com/gfx-rs/wgpu/issues/2869), [gfx-rs/wgpu#10304](https://github.com/gfx-rs/wgpu/pull/10304) | Upstream releases the hooks; remove the override and re-profile native presentation with Vulkan validation. |
| `winit` | `phiresky/winit` @ `571b50f3c2fd9911d46564d8def16f0955b194a8` | crates.io `winit 0.30.13` | Backports the hidden+confined cursor fix. Record: the `[patch.crates-io]` comment in `Cargo.toml`. | [rust-windowing/winit#4387](https://github.com/rust-windowing/winit/pull/4387) | Migrate to winit 0.31. |
| `rilua` | `vendor/rilua` (path) from crates.io `rilua 0.1.24` | upstream commit `891a5ab8cebb05ace0336ba396c2d1803049bd10` | Deterministic math, locale-independent parsing, and shared platform symbols. Record: `vendor/rilua/ROBIN_PATCHES.md` and `vendor/rilua.patch`. | None recorded in-tree | Upstream release carries the changes; re-verify the replay identity (`SPELLFORGE_RILUA_SOURCE_SHA256`). |

Two `bitcode` sources are intentional: this ledger covers the shipping codec
(the fork), while `robin_parity` pins crates.io `bitcode 0.6.9` for authoritative
v68 traces. Neither may drift to the other's source; `docs/TESTING.md`
("Wire format freezes") owns that contract and `Cargo.lock` is the record.
