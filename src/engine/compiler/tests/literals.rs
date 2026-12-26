use super::*;

#[test]
fn compiles_bigint_literals_without_a_fixed_width_limit() {
    let expected = JsBigInt::parse_radix("10000000000000000000000000000000000000000", 16).unwrap();
    assert_eq!(
        evaluate("0x10000000000000000000000000000000000000000n"),
        Value::BigInt(expected)
    );
}

#[test]
fn use_strict_directive_rejects_legacy_literals() {
    assert!(compile_script_for_test("'use strict'; 010").is_err());
    assert!(compile_script_for_test("'use strict'; '\\1'").is_err());
    assert!(compile_script_for_test("'\\1'; 'use strict'; 0").is_err());
    assert!(compile_script_for_test("'\\8'; 'use strict'; 0").is_err());
    assert!(compile_script_for_test("; 'use strict'; 010").is_ok());
    assert!(compile_script_for_test("'use\\x20strict'; 010").is_ok());
    assert!(compile_script_for_test("'not strict'\n'use strict'\n010").is_err());
    assert!(compile_script_for_test("'not strict'\n+ 'use strict'; 010").is_ok());
    assert!(compile_script_for_test("'use strict' + ''; 010").is_ok());
    assert!(compile_script_for_test("'use strict'\n!0; 010").is_ok());
    assert!(compile_script_for_test("'use strict'\nvoid 0; 010").is_ok());
}

#[test]
fn hir_script_preserves_strict_mode_metadata() {
    let strict = compile_script_for_test("'use strict'; 0").unwrap();
    let sloppy = compile_script_for_test("'use\\x20strict'; 0").unwrap();

    assert!(strict.func(0).strict);
    assert!(!sloppy.func(0).strict);
}

#[test]
fn integer_fast_path_preserves_rounding_at_mantissa_and_accumulator_boundaries() {
    use crate::engine::compiler::lexer::{Lexer, TokenKind};
    use crate::engine::compiler::parser::literals::parse_number;
    use num_bigint::BigUint;
    use num_traits::ToPrimitive;

    for bits in [31usize, 32, 52, 53, 54, 63, 64, 65, 1023, 1024] {
        let boundary = BigUint::from(1u32) << bits;
        for delta in 0..=3u32 {
            for integer in [&boundary + delta, &boundary - delta] {
                let expected = crate::engine::value::PrimitiveValue::number(
                    integer.to_f64().unwrap_or(f64::INFINITY),
                );
                for (radix, prefix) in [(2, "0b"), (8, "0o"), (10, ""), (16, "0x")] {
                    let digits = integer.to_str_radix(radix);
                    let separated = digits
                        .chars()
                        .map(|ch| ch.to_string())
                        .collect::<Vec<_>>()
                        .join("_");
                    for digits in [&digits, &separated] {
                        let source = format!("{prefix}{digits}");
                        let TokenKind::Number(number) =
                            Lexer::new(&source).next_token().unwrap().kind
                        else {
                            panic!("number token expected: {source}");
                        };
                        assert_eq!(parse_number(&number).unwrap(), expected, "{source}");
                    }
                }
            }
        }
    }
}
