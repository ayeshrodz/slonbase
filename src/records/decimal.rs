//! Exact decimal text, as scaled integers: the values of `bigint` and `decimal` number fields,
//! which a float would round.

/// The most digits a `decimal` field holds: every such value fits an `i128`, with room to add
/// two of them.
pub const MAX_PRECISION: u32 = 36;

/// Why a text isn't a value of the given scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    NotANumber,
    TooManyDecimals,
    TooLarge,
}

/// `text` (`-12.3`) in units of `10^-scale` (`-1230` at scale 2). Digits beyond the scale are
/// refused rather than rounded away, unless they are zeros.
pub fn parse(text: &str, scale: u32) -> Result<i128, Problem> {
    let text = text.trim();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let all_digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if whole.len() + fraction.len() == 0 || !all_digits(whole) || !all_digits(fraction) {
        return Err(Problem::NotANumber);
    }
    let fraction = fraction.trim_end_matches('0');
    if fraction.len() > scale as usize {
        return Err(Problem::TooManyDecimals);
    }
    let padding = scale as usize - fraction.len();
    let mut units: i128 = 0;
    for digit in whole
        .bytes()
        .chain(fraction.bytes())
        .chain(std::iter::repeat_n(b'0', padding))
    {
        units = units
            .checked_mul(10)
            .and_then(|n| n.checked_add(i128::from(digit - b'0')))
            .ok_or(Problem::TooLarge)?;
    }
    Ok(if negative { -units } else { units })
}

/// Units of `10^-scale` as text with exactly `scale` decimals, as PostgreSQL writes them.
pub fn format(units: i128, scale: u32) -> String {
    let scale = scale as usize;
    let sign = if units < 0 { "-" } else { "" };
    let digits = format!("{:0>width$}", units.unsigned_abs(), width = scale + 1);
    let (whole, fraction) = digits.split_at(digits.len() - scale);
    if scale == 0 {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{fraction}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_exactly() {
        for (text, scale, units, formatted) in [
            ("0", 2, 0, "0.00"),
            ("-0.00", 2, 0, "0.00"),
            (" 12.3 ", 2, 1230, "12.30"),
            ("-.5", 2, -50, "-0.50"),
            ("+7.", 0, 7, "7"),
            ("1.2300", 2, 123, "1.23"),
            (
                "9007199254740993.000000000000000001",
                18,
                9_007_199_254_740_993_000_000_000_000_000_001,
                "9007199254740993.000000000000000001",
            ),
        ] {
            assert_eq!(parse(text, scale), Ok(units), "{text}");
            assert_eq!(format(units, scale), formatted, "{text}");
        }
        for text in [
            "", "-", ".", "1e3", "1,5", "NaN", "inf", "1.2.3", "--1", "١",
        ] {
            assert_eq!(parse(text, 2), Err(Problem::NotANumber), "{text}");
        }
        assert_eq!(parse("1.005", 2), Err(Problem::TooManyDecimals));
        assert_eq!(parse(&"9".repeat(40), 0), Err(Problem::TooLarge));
    }
}
