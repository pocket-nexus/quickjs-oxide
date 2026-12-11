//! The core's floating-point backend: `libm` and native Wasm operations.
//!
//! Keep operations available in `core` (such as `abs`, `copysign` and bit
//! conversions) native. Transcendentals may differ in their last bits from
//! platform libm; its architecture-specific optimizations remain enabled.

pub(crate) use libm::{
    atan, atan2, cbrt, cos, cosh, exp, expm1, log, log1p, log2, log10, sin, sinh, tan, tanh,
};
#[cfg(feature = "f32")]
pub(crate) use libm::{atan2f, cosf, sinf};

#[cfg(any(test, target_arch = "wasm32"))]
mod acos;
#[cfg(any(test, target_arch = "wasm32"))]
mod asin;
#[cfg(any(test, target_arch = "wasm32"))]
mod asinh;

#[cfg(target_arch = "wasm32")]
pub(crate) use self::{acos::acos, asin::asin, asinh::asinh};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use libm::{acos, asin, asinh, ceil, floor, pow, sqrt, trunc};
#[cfg(all(not(target_arch = "wasm32"), feature = "f32"))]
pub(crate) use libm::{ceilf, floorf, sqrtf, truncf};
#[cfg(target_arch = "wasm32")]
pub(crate) use wasm::{ceil, floor, pow, sqrt, trunc};
#[cfg(all(target_arch = "wasm32", feature = "f32"))]
pub(crate) use wasm::{ceilf, floorf, sqrtf, truncf};

#[cfg(target_arch = "wasm32")]
mod wasm {
    #[cfg(feature = "f32")]
    use core::arch::wasm32::{
        f32x4_ceil, f32x4_extract_lane, f32x4_floor, f32x4_splat, f32x4_sqrt, f32x4_trunc,
    };
    use core::arch::wasm32::{
        f64x2_ceil, f64x2_extract_lane, f64x2_floor, f64x2_splat, f64x2_sqrt, f64x2_trunc,
    };

    // Scalar Wasm intrinsics are nightly-only. These stable, safe SIMD forms
    // scalarize to f64/f32 instructions when only lane zero is observed (Rust 1.99).
    // Keep the feature local; do not enable SIMD for the rest of the engine.
    #[inline]
    #[target_feature(enable = "simd128")]
    pub(crate) fn sqrt(value: f64) -> f64 {
        f64x2_extract_lane::<0>(f64x2_sqrt(f64x2_splat(value)))
    }

    #[inline]
    #[target_feature(enable = "simd128")]
    pub(crate) fn floor(value: f64) -> f64 {
        f64x2_extract_lane::<0>(f64x2_floor(f64x2_splat(value)))
    }

    #[inline]
    #[target_feature(enable = "simd128")]
    pub(crate) fn ceil(value: f64) -> f64 {
        f64x2_extract_lane::<0>(f64x2_ceil(f64x2_splat(value)))
    }

    #[inline]
    #[target_feature(enable = "simd128")]
    pub(crate) fn trunc(value: f64) -> f64 {
        f64x2_extract_lane::<0>(f64x2_trunc(f64x2_splat(value)))
    }

    #[cfg(feature = "f32")]
    #[inline]
    #[target_feature(enable = "simd128")]
    pub(crate) fn sqrtf(value: f32) -> f32 {
        f32x4_extract_lane::<0>(f32x4_sqrt(f32x4_splat(value)))
    }

    #[cfg(feature = "f32")]
    #[inline]
    #[target_feature(enable = "simd128")]
    pub(crate) fn floorf(value: f32) -> f32 {
        f32x4_extract_lane::<0>(f32x4_floor(f32x4_splat(value)))
    }

    #[cfg(feature = "f32")]
    #[inline]
    #[target_feature(enable = "simd128")]
    pub(crate) fn ceilf(value: f32) -> f32 {
        f32x4_extract_lane::<0>(f32x4_ceil(f32x4_splat(value)))
    }

    #[cfg(feature = "f32")]
    #[inline]
    #[target_feature(enable = "simd128")]
    pub(crate) fn truncf(value: f32) -> f32 {
        f32x4_extract_lane::<0>(f32x4_trunc(f32x4_splat(value)))
    }

    #[inline]
    pub(crate) fn pow(base: f64, exponent: f64) -> f64 {
        // libm's existing half-power shortcut also needs the hardware sqrt.
        // Both signs of zero produce +0 for a positive, noninteger exponent.
        if exponent == 0.5 && base >= 0.0 {
            sqrt(base.abs())
        } else {
            libm::pow(base, exponent)
        }
    }
}

/// Match `f64::rem_euclid`: correct a negative remainder with the absolute
/// modulus. An exact negative multiple retains -0; rounding can produce the
/// absolute modulus for a tiny negative input, just as with the native method.
#[inline]
pub(crate) fn rem_euclid(value: f64, modulus: f64) -> f64 {
    let remainder = value % modulus;
    if remainder < 0.0 {
        remainder + modulus.abs()
    } else {
        remainder
    }
}

/// Match `f64::fract` by subtracting truncation, including +0 for negative
/// integers and NaN for infinities. Negative nonintegral inputs retain their sign.
#[inline]
pub(crate) fn fract(value: f64) -> f64 {
    value - trunc(value)
}

/// Match `f64::log(base)`'s quotient. Use only for estimates whose exact
/// comparisons subsequently correct the result (the radix formatter).
#[inline]
pub(crate) fn log_base(value: f64, base: f64) -> f64 {
    log(value) / log(base)
}

/// ECMAScript `Math.round` on `f32`: halves round toward +∞ on the 32-bit
/// representation, preserving `-0.0` for `[-0.5, -0.0]` with zero `f64` ops.
#[cfg(any(feature = "f32", test))]
#[inline]
pub(crate) fn round_half_up_f32(value: f32) -> f32 {
    let mut bits = value.to_bits();
    let exponent = (bits >> 23) & 0xff;
    if exponent < 127 {
        if exponent == 126 && bits != 0xbf00_0000 {
            bits = (bits & (1 << 31)) | (127 << 23);
        } else {
            bits &= 1 << 31;
        }
    } else if exponent < 127 + 23 {
        let sign = bits >> 31;
        let one = 1u32 << (23 - (exponent - 127));
        let fraction = one - 1;
        bits = bits.wrapping_add((one >> 1).wrapping_sub(sign));
        bits &= !fraction;
    }
    f32::from_bits(bits)
}

/// ECMAScript `Math.min(x, y)` on `f32`: propagates `NaN` and orders `-0.0 < +0.0`.
#[cfg(any(feature = "f32", test))]
#[inline]
pub(crate) fn min_f32(x: f32, y: f32) -> f32 {
    if x.is_nan() || y.is_nan() {
        f32::NAN
    } else if x < y || (x == y && x.is_sign_negative()) {
        x
    } else {
        y
    }
}

/// ECMAScript `Math.max(x, y)` on `f32`: propagates `NaN` and orders `-0.0 < +0.0`.
#[cfg(any(feature = "f32", test))]
#[inline]
pub(crate) fn max_f32(x: f32, y: f32) -> f32 {
    if x.is_nan() || y.is_nan() {
        f32::NAN
    } else if x > y || (x == y && x.is_sign_positive()) {
        x
    } else {
        y
    }
}

/// ECMAScript `ToInt32(f64::from(value))` directly on `f32` without `f64` conversion.
#[cfg(any(feature = "f32", test))]
#[inline]
pub(crate) fn f32_to_int32(value: f32) -> i32 {
    if value > -2_147_483_648.0 && value < 2_147_483_648.0 {
        return value as i32;
    }
    let bits = value.to_bits();
    let exp = ((bits >> 23) & 0xff) as i32 - 127;
    if !(0..55).contains(&exp) {
        return 0;
    }
    let mant = (bits & 0x007f_ffff) | 0x0080_0000;
    let mag = if exp >= 23 {
        mant << (exp - 23)
    } else {
        mant >> (23 - exp)
    };
    if (bits >> 31) != 0 {
        mag.wrapping_neg() as i32
    } else {
        mag as i32
    }
}

/// Converts an unboxed `f32` to a canonical JS [`crate::Value`] (`Int32` when
/// integral in `i32` range and not `-0.0`, else IEEE-754 `f64` `Number`) using
/// pure integer bit operations so 32-bit FPU targets never call `__extendsfdf2`.
#[cfg(any(feature = "f32", test))]
#[inline]
pub(crate) fn value_from_f32(value: f32) -> crate::Value {
    let bits = value.to_bits();
    if bits == 0 {
        return crate::Value::int32(0);
    }
    let exp8 = (bits >> 23) & 0xff;
    if (127..158).contains(&exp8) {
        let shift = exp8 - 127;
        let mant = (bits & 0x007f_ffff) | 0x0080_0000;
        if shift >= 23 || (mant & ((1u32 << (23 - shift)) - 1)) == 0 {
            let mag = if shift >= 23 {
                mant << (shift - 23)
            } else {
                mant >> (23 - shift)
            };
            let signed = if (bits >> 31) != 0 {
                mag.wrapping_neg() as i32
            } else {
                mag as i32
            };
            return crate::Value::int32(signed);
        }
    } else if bits == 0xcf00_0000 {
        return crate::Value::int32(i32::MIN);
    }
    if exp8 == 0xff {
        return if (bits & 0x007f_ffff) != 0 {
            crate::Value::from_raw(crate::value::CANONICAL_NAN)
        } else {
            let sign64 = ((bits >> 31) as u64) << 63;
            crate::Value::from_raw(sign64 | 0x7ff0_0000_0000_0000)
        };
    }
    if exp8 == 0 {
        if bits == 0x8000_0000 {
            return crate::Value::from_raw(0x8000_0000_0000_0000);
        }
        let mant = bits & 0x007f_ffff;
        let lz = mant.leading_zeros() - 8;
        let norm_mant = (mant << lz) & 0x007f_ffff;
        let exp64 = (1023 - 127 + 1 - lz) as u64;
        let bits64 = (((bits >> 31) as u64) << 63) | (exp64 << 52) | ((norm_mant as u64) << 29);
        return crate::Value::from_raw(bits64);
    }
    let sign64 = ((bits >> 31) as u64) << 63;
    let exp64 = ((exp8 as u64) + (1023 - 127)) << 52;
    let mant64 = ((bits & 0x007f_ffff) as u64) << 29;
    crate::Value::from_raw(sign64 | exp64 | mant64)
}

#[cfg(test)]
mod tests {
    use super::{fract, rem_euclid};

    #[test]
    fn fractional_part_edges() {
        assert_eq!(fract(-1.25), -0.25);
        assert_eq!(fract(-1.0).to_bits(), 0.0f64.to_bits());
        assert_eq!(fract(-0.0).to_bits(), 0.0f64.to_bits());
        assert_eq!(
            fract(-f64::from_bits(1)).to_bits(),
            (-f64::from_bits(1)).to_bits()
        );
        assert!(fract(f64::INFINITY).is_nan());
        assert!(fract(f64::NEG_INFINITY).is_nan());
        assert!(fract(f64::NAN).is_nan());
    }

    #[test]
    fn euclidean_remainder_edges() {
        assert_eq!(rem_euclid(-5.0, -3.0), 1.0);
        assert_eq!(rem_euclid(-6.0, 3.0).to_bits(), (-0.0f64).to_bits());
        assert_eq!(rem_euclid(-f64::from_bits(1), 3.0), 3.0);
        assert!(rem_euclid(1.0, 0.0).is_nan());
        assert!(rem_euclid(f64::INFINITY, 3.0).is_nan());
        assert!(rem_euclid(f64::NAN, 3.0).is_nan());
    }

    #[test]
    fn f32_conversions_and_rounding_match_ecmascript() {
        use super::{f32_to_int32, max_f32, min_f32, round_half_up_f32, value_from_f32};
        use crate::vm::number::{number, to_int32};

        assert_eq!(round_half_up_f32(-0.5).to_bits(), (-0.0f32).to_bits());
        assert_eq!(round_half_up_f32(-0.0).to_bits(), (-0.0f32).to_bits());
        assert_eq!(round_half_up_f32(0.5), 1.0);
        assert_eq!(round_half_up_f32(-2.5), -2.0);
        assert_eq!(round_half_up_f32(-2.500_01), -3.0);
        assert_eq!(min_f32(0.0, -0.0).to_bits(), (-0.0f32).to_bits());
        assert_eq!(min_f32(-0.0, 0.0).to_bits(), (-0.0f32).to_bits());
        assert_eq!(max_f32(-0.0, 0.0).to_bits(), 0.0f32.to_bits());
        assert_eq!(max_f32(0.0, -0.0).to_bits(), 0.0f32.to_bits());
        assert!(min_f32(f32::NAN, 1.0).is_nan());
        assert!(max_f32(1.0, f32::NAN).is_nan());

        let samples: &[u32] = &[
            0x0000_0000,
            0x8000_0000,
            0x0000_0001,
            0x8000_0001,
            0x007f_ffff,
            0x807f_ffff,
            0x0080_0000,
            0x3f00_0000,
            0xbf00_0000,
            0x3f80_0000,
            0xbf80_0000,
            0x4b7f_ffff,
            0x4b80_0000,
            0xcb80_0000,
            0x4f00_0000,
            0xcf00_0000,
            0x4f80_0000,
            0xcf80_0000,
            0x5a80_0000,
            0x5b00_0000,
            0x7f7f_ffff,
            0xff7f_ffff,
            0x7f80_0000,
            0xff80_0000,
            0x7fc0_0000,
            0xffc0_0001,
        ];
        for &base in samples {
            for delta in [-1i32, 0, 1] {
                let bits = base.wrapping_add(delta as u32);
                let f = f32::from_bits(bits);
                let got_val = value_from_f32(f);
                let exp_val = number(f64::from(f));
                if f.is_nan() {
                    assert!(got_val.as_f64().unwrap().is_nan());
                } else {
                    assert_eq!(got_val.bits(), exp_val.bits(), "bits={bits:#010x} f={f}");
                }
                assert_eq!(
                    f32_to_int32(f),
                    to_int32(f64::from(f)),
                    "to_int32 mismatch at bits={bits:#010x} f={f}"
                );
            }
        }
    }
}

#[cfg(test)]
mod inverse_tests {
    fn same(actual: f64, expected: f64) {
        if expected.is_nan() {
            assert!(actual.is_nan());
        } else {
            assert_eq!(actual.to_bits(), expected.to_bits());
        }
    }

    #[test]
    fn inverse_functions_keep_libm_boundaries_and_signed_zero() {
        for value in [
            0.0,
            -0.0,
            f64::from_bits(1),
            -f64::from_bits(1),
            f64::MIN_POSITIVE,
            0.5,
            -0.5,
            0.975,
            -0.975,
            1.0,
            -1.0,
            2.0,
            -2.0,
            67_108_864.0,
            -67_108_864.0,
            f64::MAX,
            -f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
        ] {
            same(super::acos::acos(value), libm::acos(value));
            same(super::asin::asin(value), libm::asin(value));
            same(super::asinh::asinh(value), libm::asinh(value));
        }
        for boundary in [
            0x0010_0000_0000_0000u64,
            0x3c60_0000_0000_0000,
            0x3c60_0001_0000_0000,
            0x3e50_0000_0000_0000,
            0x3fe0_0000_0000_0000,
            0x3fef_3333_0000_0000,
            0x3ff0_0000_0000_0000,
            0x4000_0000_0000_0000,
            0x4190_0000_0000_0000,
        ] {
            for bits in [boundary - 1, boundary, boundary + 1] {
                for bits in [bits, bits | (1 << 63)] {
                    let value = f64::from_bits(bits);
                    same(super::acos::acos(value), libm::acos(value));
                    same(super::asin::asin(value), libm::asin(value));
                    same(super::asinh::asinh(value), libm::asinh(value));
                }
            }
        }
        for index in 1..2048 {
            let bits = (f64::from(index) / 1024.0 - 1.0).to_bits();
            for bits in [bits.wrapping_sub(1), bits, bits.wrapping_add(1)] {
                let value = f64::from_bits(bits);
                same(super::acos::acos(value), libm::acos(value));
                same(super::asin::asin(value), libm::asin(value));
                same(super::asinh::asinh(value), libm::asinh(value));
            }
        }
    }
}
