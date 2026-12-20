//! The `page` and `perPage` query parameters of the list endpoints.

use std::collections::HashMap;

/// A list's `page` and `perPage`, both from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Paging {
    pub page: i64,
    pub per_page: i64,
}

impl Paging {
    /// Reads `page` (default 1) and `perPage` (`default`, at most `max`) from a query. A value
    /// that isn't a whole number from 1 to `i64::MAX` is as if it was left out.
    pub fn from_query(query: &HashMap<String, String>, default: i64, max: i64) -> Self {
        let number = |name: &str| {
            query
                .get(name)
                .and_then(|p| p.parse::<i64>().ok())
                .filter(|p| *p >= 1)
        };
        Paging {
            page: number("page").unwrap_or(1),
            per_page: number("perPage").unwrap_or(default).min(max),
        }
    }

    /// The rows before the page (saturating, for a `page` near `i64::MAX`).
    pub fn offset(&self) -> i64 {
        (self.page - 1).saturating_mul(self.per_page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn parse(pairs: &[(&str, &str)]) -> (i64, i64) {
        let p = Paging::from_query(&query(pairs), 30, 1000);
        (p.page, p.per_page)
    }

    #[test]
    fn defaults_when_absent() {
        assert_eq!(parse(&[]), (1, 30));
    }

    #[test]
    fn reads_both_values() {
        assert_eq!(parse(&[("page", "3"), ("perPage", "50")]), (3, 50));
    }

    #[test]
    fn per_page_is_capped_but_page_is_not() {
        assert_eq!(parse(&[("perPage", "1000")]).1, 1000);
        assert_eq!(parse(&[("perPage", "1001")]).1, 1000);
        assert_eq!(parse(&[("page", "5000000")]).0, 5_000_000);
        let p = Paging::from_query(&query(&[("perPage", "600")]), 30, 500);
        assert_eq!(p.per_page, 500);
    }

    #[test]
    fn invalid_values_fall_back() {
        for bad in ["0", "-1", "-30", "abc", "", "1.5", " 2"] {
            assert_eq!(
                parse(&[("page", bad), ("perPage", bad)]),
                (1, 30),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn numbers_too_big_to_parse_fall_back() {
        let big = "99999999999999999999";
        assert_eq!(parse(&[("page", big), ("perPage", big)]), (1, 30));
        let beyond = "9223372036854775808"; // i64::MAX + 1
        assert_eq!(parse(&[("page", beyond), ("perPage", beyond)]), (1, 30));
    }

    #[test]
    fn offset_counts_the_rows_before_the_page() {
        let p = Paging {
            page: 1,
            per_page: 30,
        };
        assert_eq!(p.offset(), 0);
        let p = Paging {
            page: 3,
            per_page: 50,
        };
        assert_eq!(p.offset(), 100);
    }

    #[test]
    fn offset_saturates() {
        let p = Paging {
            page: i64::MAX,
            per_page: 1000,
        };
        assert_eq!(p.offset(), i64::MAX);
    }
}
