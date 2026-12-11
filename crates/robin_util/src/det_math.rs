//! Deterministic transcendental wrappers for simulation code.
//!
//! Tick-reachable and load-time simulation math must produce bit-identical
//! results on every target (native vs wasm). The stdlib float methods defer
//! to the platform libm, whose results can differ by an ULP between e.g.
//! glibc and wasm — equality held only by luck (Step B1 gate). These
//! wrappers go through the pure-Rust `libm` crate instead, built with
//! `default-features = false` plus `force-soft-floats`, so the results are
//! bit-identical cross-target by construction: libm's `configure.rs` only
//! emits `arch_enabled`/`intrinsics_enabled` when neither
//! `force-soft-floats` nor the absence of `arch`/`unstable-intrinsics`
//! says otherwise, and the transcendental polynomials used here contain
//! no `mul_add`/`fma` (only the unused `cbrtf` does).
//!
//! Accuracy is ≤1-ULP-class versus the system libm. That is acceptable
//! for gameplay: the requirement is cross-target *identity*, not correct
//! rounding. `sqrt` and `powi` are deliberately not wrapped: `sqrt` is
//! IEEE-exact on every target and `powi` is repeated multiplication.
//!
//! Presentation-only callers (rendering, mouse, viewport) must NOT use
//! this module; only simulation/load-time paths belong here.

#[inline]
pub fn sin_f32(x: f32) -> f32 {
    libm::sinf(x)
}

#[inline]
pub fn cos_f32(x: f32) -> f32 {
    libm::cosf(x)
}

#[inline]
pub fn sin_cos_f32(x: f32) -> (f32, f32) {
    libm::sincosf(x)
}

#[inline]
pub fn tan_f32(x: f32) -> f32 {
    libm::tanf(x)
}

#[inline]
pub fn acos_f32(x: f32) -> f32 {
    libm::acosf(x)
}

#[inline]
pub fn atan_f32(x: f32) -> f32 {
    libm::atanf(x)
}

#[inline]
pub fn hypot_f32(x: f32, y: f32) -> f32 {
    libm::hypotf(x, y)
}

#[inline]
pub fn ln_f32(x: f32) -> f32 {
    libm::logf(x)
}

#[inline]
pub fn sin_f64(x: f64) -> f64 {
    libm::sin(x)
}

#[inline]
pub fn cos_f64(x: f64) -> f64 {
    libm::cos(x)
}

#[inline]
pub fn sin_cos_f64(x: f64) -> (f64, f64) {
    libm::sincos(x)
}

#[inline]
pub fn atan_f64(x: f64) -> f64 {
    libm::atan(x)
}

#[inline]
pub fn ln_f64(x: f64) -> f64 {
    libm::log(x)
}

#[inline]
pub fn hypot_f64(x: f64, y: f64) -> f64 {
    libm::hypot(x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_values_are_exact() {
        assert_eq!(sin_f32(0.0).to_bits(), 0.0f32.to_bits());
        assert_eq!(cos_f32(0.0).to_bits(), 1.0f32.to_bits());
        assert_eq!(tan_f32(0.0).to_bits(), 0.0f32.to_bits());
        assert_eq!(sin_f64(0.0).to_bits(), 0.0f64.to_bits());
        assert_eq!(cos_f64(0.0).to_bits(), 1.0f64.to_bits());
        assert_eq!(ln_f64(1.0).to_bits(), 0.0f64.to_bits());
        assert_eq!(ln_f32(1.0).to_bits(), 0.0f32.to_bits());
        assert_eq!(hypot_f32(3.0, 4.0).to_bits(), 5.0f32.to_bits());
        assert_eq!(hypot_f64(3.0, 4.0).to_bits(), 5.0f64.to_bits());
        let (s, c) = sin_cos_f32(0.0);
        assert_eq!(s.to_bits(), 0.0f32.to_bits());
        assert_eq!(c.to_bits(), 1.0f32.to_bits());
    }

    #[test]
    fn within_a_few_ulps_of_std() {
        // Sanity only: identity across targets is the contract, closeness
        // to the platform libm just guards against a wrong-function mixup.
        for x in [0.1f32, 0.5, 1.0, 3.0, -2.25, 6.0] {
            assert!((sin_f32(x) - x.sin()).abs() < 1e-6, "sin_f32({x})");
            assert!((cos_f32(x) - x.cos()).abs() < 1e-6, "cos_f32({x})");
            assert!((tan_f32(x) - x.tan()).abs() < 1e-5, "tan_f32({x})");
            assert!((atan_f32(x) - x.atan()).abs() < 1e-6, "atan_f32({x})");
        }
        for x in [0.5f32, 0.9, -0.9] {
            assert!((acos_f32(x) - x.acos()).abs() < 1e-6, "acos_f32({x})");
        }
        assert!((hypot_f32(1.5, -2.5) - 1.5f32.hypot(-2.5)).abs() < 1e-6);
        assert!((ln_f32(2.0) - 2.0f32.ln()).abs() < 1e-6);
        for x in [0.1f64, 0.5, 1.0, 3.0, -2.25, 6.0] {
            assert!((sin_f64(x) - x.sin()).abs() < 1e-12, "sin_f64({x})");
            assert!((cos_f64(x) - x.cos()).abs() < 1e-12, "cos_f64({x})");
            assert!((atan_f64(x) - x.atan()).abs() < 1e-12, "atan_f64({x})");
        }
        assert!((hypot_f64(1.5, -2.5) - 1.5f64.hypot(-2.5)).abs() < 1e-12);
        assert!((ln_f64(2.0) - 2.0f64.ln()).abs() < 1e-12);
    }
}
