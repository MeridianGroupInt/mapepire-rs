//! Exact base-ten normalization for Db2 DECIMAL keys.

/// The server may render very small numbers in scientific notation.
/// Keep the exponent separate so even an extreme exponent cannot drive
/// allocation. Only the validated declared precision bounds the output.
pub(super) fn decimal(text: &str, precision: usize, scale: usize, wire: bool) -> Option<String> {
    let magnitude = text.strip_prefix('-').unwrap_or(text);
    let (mantissa, exponent) = match magnitude.split_once(['e', 'E']) {
        Some((n, e)) if wire => (n, e.parse::<i32>().ok()?),
        Some(_) => return None,
        None => (magnitude, 0),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((_, "")) => return None,
        Some(parts) => parts,
        None => (mantissa, ""),
    };
    if whole.is_empty()
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }

    // Remove insignificant zeros on both sides of the decimal point.
    let digits = [whole, fraction].concat();
    let nonzero = digits.trim_start_matches('0');
    let significant = nonzero.trim_end_matches('0');
    let point = if significant.is_empty() {
        0
    } else {
        i64::try_from(whole.len()).ok()? - i64::try_from(digits.len() - nonzero.len()).ok()?
            + i64::from(exponent)
    };
    let scale = i64::try_from(scale).ok()?;
    if point + scale > i64::try_from(precision).ok()?
        || point + scale < i64::try_from(significant.len()).ok()?
    {
        return None;
    }

    let mut output = String::new();
    if text.starts_with('-') && !significant.is_empty() {
        output.push('-');
    }
    for i in -point.max(1)..scale {
        if i == 0 {
            output.push('.');
        }
        let digit = usize::try_from(i + point)
            .ok()
            .and_then(|n| significant.as_bytes().get(n));
        output.push(char::from(*digit.unwrap_or(&b'0')));
    }
    Some(output)
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;

    use super::decimal;

    #[test]
    fn test_decimal_exact_bounds() {
        for (input, output) in [
            ("1.20", "1.20"),
            ("-0.00", "0.00"),
            ("0001", "1.00"),
            ("-009.990", "-9.99"),
        ] {
            assert_eq!(decimal(input, 3, 2, false).as_deref(), Some(output));
        }
        for invalid in [
            "", "-", "+1", ".1", "1.", "1e0", "1.001", "10", "0x1", " 1", "1.0.0",
        ] {
            assert_eq!(decimal(invalid, 3, 2, false), None);
        }
        assert_eq!(decimal("1E-7", 7, 7, true).as_deref(), Some("0.0000001"));
        assert_eq!(decimal("-12.30E+2", 4, 0, true).as_deref(), Some("-1230"));
        assert_eq!(decimal("1e2147483647", 63, 0, true), None);
        assert_eq!(decimal("1e-2147483648", 63, 0, true), None);
        assert_eq!(decimal(&"9".repeat(63), 63, 0, false), Some("9".repeat(63)));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]
        #[test]
        fn test_decimal_padding_aliases(n in 0..100_000_000_000_000_000_u64, fraction in 0..100_u8) {
            let canonical = format!("{n}.{fraction:02}");
            let text = format!("000{canonical}000");
            prop_assert_eq!(decimal(&text,19,2,false),Some(canonical));
            let overflow = format!("{text}1"); prop_assert!(decimal(&overflow,19,2,false).is_none());
        }
    }
}
