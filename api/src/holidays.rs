//! Public holidays in Poland, when the practice is closed.

use chrono::{Datelike, Days, NaiveDate};

const FIXED: [(u32, u32); 10] =
    [(1, 1), (1, 6), (5, 1), (5, 3), (8, 15), (11, 1), (11, 11), (12, 24), (12, 25), (12, 26)];

pub fn is_holiday(date: NaiveDate) -> bool {
    if FIXED.contains(&(date.month(), date.day())) {
        return true;
    }
    let easter = easter(date.year());
    // Easter Sunday and Monday, Pentecost, Corpus Christi.
    [0, 1, 49, 60].iter().any(|&days| easter + Days::new(days) == date)
}

/// Gregorian Easter (Meeus/Jones/Butcher).
fn easter(year: i32) -> NaiveDate {
    let a = year % 19;
    let (b, c) = (year / 100, year % 100);
    let (d, e) = (b / 4, b % 4);
    let g = (b - (b + 8) / 25 + 1) / 3;
    let h = (19 * a + b - d - g + 15) % 30;
    let l = (32 + 2 * e + 2 * (c / 4) - h - c % 4) % 7;
    let m = (a + 11 * h + 22 * l) / 451;
    let n = h + l - 7 * m + 114;
    NaiveDate::from_ymd_opt(year, (n / 31) as u32, (n % 31 + 1) as u32).expect("valid Easter date")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_fixed_and_movable_holidays() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        for holiday in [d(2027, 1, 6), d(2026, 12, 24), d(2026, 4, 6), d(2027, 3, 29), d(2027, 5, 27)] {
            assert!(is_holiday(holiday), "{holiday}");
        }
        for working in [d(2026, 12, 28), d(2027, 3, 30), d(2027, 5, 28)] {
            assert!(!is_holiday(working), "{working}");
        }
    }
}
