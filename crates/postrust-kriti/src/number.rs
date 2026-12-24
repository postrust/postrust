//! Numbers as Kriti has them: decimal, of any size, and never rounded.
//!
//! `serde_json` has them as their digits or as an `f64`, depending on a
//! feature that any crate of a build may turn on. So they are read out of
//! their text here, which is right in both cases.

use serde_json::Number;
use std::cmp::Ordering;

/// `digits` times ten to the `exponent`: Haskell's `Scientific`.
#[derive(Debug, Clone)]
pub(crate) struct Decimal {
    negative: bool,
    /// Without zeros in front, and so empty for zero.
    digits: String,
    exponent: i64,
}

/// The largest power of ten that is written out rather than as one: aeson's.
/// What is written stays short whatever number a client sends.
const MAX_WRITTEN_OUT: i64 = 1024;

impl Decimal {
    pub(crate) fn of(number: &Number) -> Self {
        let text = number.to_string();
        let (negative, text) = match text.strip_prefix('-') {
            Some(text) => (true, text),
            None => (false, text.as_str()),
        };
        let (digits, power) = match text.split_once(['e', 'E']) {
            Some((digits, power)) => (digits, power),
            None => (text, "0"),
        };
        let power = match power.strip_prefix('+').unwrap_or(power).parse::<i64>() {
            Ok(power) => power,
            // Of digits, and so too many of them.
            Err(_) if power.starts_with('-') => i64::MIN / 2,
            Err(_) => i64::MAX / 2,
        };
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        let digits = format!("{whole}{fraction}");
        let digits = digits.trim_start_matches('0').to_string();
        Decimal {
            negative: negative && !digits.is_empty(),
            digits,
            exponent: power.saturating_sub(fraction.len() as i64),
        }
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.digits.is_empty()
    }

    /// The digits up to the last that is not zero, and where the point goes:
    /// before the first of them for 0, after it for 1.
    fn significant(&self) -> (&str, i64) {
        let point = self.exponent.saturating_add(self.digits.len() as i64);
        (self.digits.trim_end_matches('0'), point)
    }

    /// The number as aeson writes it, which is what a string with it in it
    /// has: `5.0e-2` for 0.05, and `1000` for 1e3.
    pub(crate) fn write(&self) -> String {
        let mut out = String::new();
        if self.negative {
            out.push('-');
        }
        if (0..=MAX_WRITTEN_OUT).contains(&self.exponent) {
            match self.is_zero() {
                true => out.push('0'),
                false => {
                    out.push_str(&self.digits);
                    out.extend((0..self.exponent).map(|_| '0'));
                }
            }
            return out;
        }
        let (digits, point) = match self.is_zero() {
            true => ("0", 0),
            false => self.significant(),
        };
        if (0..=7).contains(&point) {
            // `chars` and not a slice: no index can be wrong.
            let point = point as usize;
            let whole = digits.chars().chain(std::iter::repeat('0')).take(point);
            match point {
                0 => out.push('0'),
                _ => out.extend(whole),
            }
            out.push('.');
            let before = out.len();
            out.extend(digits.chars().skip(point));
            if out.len() == before {
                out.push('0');
            }
            return out;
        }
        let mut digits = digits.chars();
        out.extend(digits.next());
        out.push('.');
        match digits.as_str() {
            "" => out.push('0'),
            rest => out.push_str(rest),
        }
        out.push_str(&format!("e{}", point.saturating_sub(1)));
        out
    }

    /// Which is the larger, however each is written: 1.0 is 1.
    pub(crate) fn compare(&self, other: &Self) -> Ordering {
        let sign = |of: &Self| match (of.is_zero(), of.negative) {
            (true, _) => 0,
            (false, true) => -1,
            (false, false) => 1,
        };
        let of_magnitude = || {
            let ((mine, point), (theirs, their_point)) = (self.significant(), other.significant());
            // Text orders digits right once the point is in one place, since
            // neither ends with a zero.
            point.cmp(&their_point).then_with(|| mine.cmp(theirs))
        };
        sign(self).cmp(&sign(other)).then_with(|| match sign(self) {
            0 => Ordering::Equal,
            1 => of_magnitude(),
            _ => of_magnitude().reverse(),
        })
    }

    /// The number if it is whole and fits, for an item of an array.
    pub(crate) fn as_index(&self) -> Option<i64> {
        let (digits, point) = self.significant();
        if digits.is_empty() {
            return Some(0);
        }
        // Nineteen digits are the most there are.
        if point > 19 || point < digits.len() as i64 {
            return None;
        }
        let zeros = point as usize - digits.len();
        let mut text = String::from(if self.negative { "-" } else { "" });
        text.push_str(digits);
        text.extend(std::iter::repeat_n('0', zeros));
        text.parse().ok()
    }

    /// One divided by it, where that has an end and is not longer than a
    /// `u128`: Kriti fails on a number without one.
    pub(crate) fn inverse(&self) -> Option<Number> {
        let (digits, point) = self.significant();
        // Beyond this an exponent was cut to fit.
        if self.exponent.unsigned_abs() > u64::from(u32::MAX) {
            return None;
        }
        let mut rest: u128 = digits.parse().ok()?;
        let exponent = point.checked_sub(digits.len() as i64)?;
        let mut count = |factor: u128| {
            let mut times = 0u32;
            while rest != 0 && rest.is_multiple_of(factor) {
                rest /= factor;
                times += 1;
            }
            times
        };
        let (twos, fives) = (count(2), count(5));
        if rest != 1 {
            return None;
        }
        // 1 / (2^a * 5^b) is 2^(m-a) * 5^(m-b) / 10^m, for the larger, m.
        let power = twos.max(fives);
        let top = 2u128
            .checked_pow(power - twos)?
            .checked_mul(5u128.checked_pow(power - fives)?)?;
        let exponent = exponent.checked_neg()?.checked_sub(i64::from(power))?;
        let inverse = Decimal {
            negative: self.negative,
            digits: top.to_string(),
            exponent,
        };
        serde_json::from_str(&inverse.write()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn of(text: &str) -> Decimal {
        Decimal::of(&serde_json::from_str(text).unwrap())
    }

    /// Worked out from `scientificBuilder` and aeson's use of it.
    #[test]
    fn a_number_is_written_as_aeson_does() {
        for (number, written) in [
            ("0", "0"),
            ("-0", "0"),
            ("0.0", "0.0"),
            ("42", "42"),
            ("-42", "-42"),
            ("1e3", "1000"),
            ("1.5e3", "1500"),
            ("1.50", "1.5"),
            ("1.00", "1.0"),
            ("10.0", "10.0"),
            ("0.1", "0.1"),
            ("0.05", "5.0e-2"),
            ("-0.0125", "-1.25e-2"),
            ("1234567.5", "1234567.5"),
            ("12345678.9", "1.23456789e7"),
            ("77.486891", "77.486891"),
            (
                "123456789012345678901234567890",
                "123456789012345678901234567890",
            ),
            ("1e2000", "1.0e2000"),
            ("0.00000001e8", "1"),
        ] {
            assert_eq!(of(number).write(), written, "{number}");
        }
    }

    #[test]
    fn numbers_are_ordered_by_what_they_are() {
        let order = [
            "-1e99999999999999999999",
            "-20",
            "-3",
            "-0.5",
            "0",
            "1e-99999999999999999999",
            "0.05",
            "0.5",
            "1",
            "1.01",
            "9",
            "10",
            "99",
            "1e2",
            "1e99999999999999999999",
        ];
        for (i, a) in order.iter().enumerate() {
            for (j, b) in order.iter().enumerate() {
                assert_eq!(of(a).compare(&of(b)), i.cmp(&j), "{a} and {b}");
            }
        }
        assert_eq!(of("1.0").compare(&of("1")), Ordering::Equal);
        assert_eq!(of("0.0").compare(&of("-0")), Ordering::Equal);
    }

    #[test]
    fn an_index_is_whole_and_fits() {
        for (number, index) in [
            ("0", Some(0)),
            ("0.0", Some(0)),
            ("12", Some(12)),
            ("1.0", Some(1)),
            ("1.2e1", Some(12)),
            ("-3", Some(-3)),
            ("1.5", None),
            ("9223372036854775807", Some(i64::MAX)),
            ("9223372036854775808", None),
            ("1e400", None),
            ("1e-400", None),
        ] {
            assert_eq!(of(number).as_index(), index, "{number}");
        }
    }

    #[test]
    fn an_inverse_is_exact_or_not_at_all() {
        for (number, inverse) in [
            ("4", Some("0.25")),
            ("-0.5", Some("-2")),
            ("20", Some("5.0e-2")),
            ("0.001", Some("1000")),
            ("3", None),
            ("0", None),
            ("1e99999999999999999999", None),
        ] {
            let found = of(number).inverse().map(|n| Decimal::of(&n).write());
            assert_eq!(found.as_deref(), inverse, "{number}");
        }
    }
}
