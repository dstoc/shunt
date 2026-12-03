//! Timer decisions. Inputs and checkpoints are UTC epoch minutes.
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use chrono_tz::Tz;
use croner::{Cron, Weekday};

const DAY: i64 = 1440;
const HORIZON: i64 = (8 * 366 + 2) * DAY;
const MAX_STEPS: usize = 256;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidPattern,
    UnknownZone,
    ImpossibleCalendar,
    Range,
    Match,
}
pub struct Schedule {
    cron: Cron,
    zone: Tz,
}

fn calendar(cron: &Cron, date: NaiveDate) -> Result<bool, Error> {
    let p = &cron.pattern;
    let weekday = Weekday::from_days_from_sunday(date.weekday().num_days_from_sunday());
    Ok(p.month_match(date.month()).map_err(|_| Error::Match)?
        && p.day_match(date.year(), date.month(), date.day(), weekday)
            .map_err(|_| Error::Match)?)
}

impl Schedule {
    pub fn parse(expr: &str, zone: &str) -> Result<Self, Error> {
        if expr.len() > 256
            || expr.split_ascii_whitespace().count() != 5
            || expr
                .split_ascii_whitespace()
                .any(|field| field.split(',').any(str::is_empty))
            || !expr
                .bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_whitespace() || b"*,/-".contains(&b))
        {
            return Err(Error::InvalidPattern);
        }
        let zone = zone.parse().map_err(|_| Error::UnknownZone)?;
        let cron: Cron = expr.parse().map_err(|_| Error::InvalidPattern)?;
        // With unrestricted weekday only day and month matter: a leap year
        // contains every possible month/day. Otherwise test a Gregorian cycle.
        let days = if cron.pattern.is_dow_wildcard() {
            366
        } else {
            146097
        };
        let start = NaiveDate::from_ymd_opt(2000, 1, 1).unwrap();
        for date in start.iter_days().take(days) {
            if calendar(&cron, date)? {
                return Ok(Self { cron, zone });
            }
        }
        Err(Error::ImpossibleCalendar)
    }

    pub fn matches(&self, minute: i64) -> Result<bool, Error> {
        let local = instant(minute)?.with_timezone(&self.zone);
        self.cron.is_time_matching(&local).map_err(|_| Error::Match)
    }

    pub fn chunk(&self, work: Cursor) -> Result<Search, Error> {
        let mut next = work.next;
        for _ in 0..MAX_STEPS {
            if next >= work.end {
                break;
            }
            if next.rem_euclid(DAY) == 0 {
                // IANA offsets have magnitude < 24h. A UTC day can only
                // touch these three civil dates, even across a date-line change.
                let d = instant(next)?.date_naive();
                if !calendar(&self.cron, d.pred_opt().ok_or(Error::Range)?)?
                    && !calendar(&self.cron, d)?
                    && !calendar(&self.cron, d.succ_opt().ok_or(Error::Range)?)?
                {
                    next = (next + DAY).min(work.end);
                    continue;
                }
            }
            if self.matches(next)? {
                return Ok(Search::Found(next));
            }
            next += 1;
        }
        if next >= work.end {
            Ok(Search::HorizonReached(next - 1))
        } else {
            Ok(Search::Pending(Cursor { next, ..work }))
        }
    }
}
fn instant(minute: i64) -> Result<DateTime<Utc>, Error> {
    DateTime::from_timestamp(minute.checked_mul(60).ok_or(Error::Range)?, 0).ok_or(Error::Range)
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    next: i64,
    end: i64,
}
impl Cursor {
    pub fn strictly_after(minute: i64) -> Result<Self, Error> {
        let next = minute.checked_add(1).ok_or(Error::Range)?;
        let end = next.checked_add(HORIZON).ok_or(Error::Range)?;
        // Future scheduling only. Avoid historical sub-minute zone offsets and
        // stop before the parser's supported upper year, including zone offsets.
        if instant(next)?.year() < 2000 || instant(end)?.year() >= 5000 {
            return Err(Error::Range);
        }
        Ok(Self { next, end })
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum Search {
    Found(i64),
    Pending(Cursor),
    HorizonReached(i64),
}
#[cfg(test)]
mod tests {
    use super::*;
    fn m(s: &str) -> i64 {
        s.parse::<DateTime<Utc>>()
            .unwrap()
            .timestamp()
            .div_euclid(60)
    }
    fn find(s: &Schedule, after: i64) -> (i64, usize) {
        let mut c = Cursor::strictly_after(after).unwrap();
        for chunks in 1..100_000 {
            match s.chunk(c).unwrap() {
                Search::Found(x) => return (x, chunks),
                Search::Pending(k) => {
                    assert!(k.next > c.next);
                    c = k
                }
                Search::HorizonReached(_) => panic!("unexpected horizon"),
            }
        }
        panic!("search exhausted test budget")
    }
    #[test]
    fn impossible_is_a_calendar_proof() {
        assert!(matches!(
            Schedule::parse("0 0 30,31 2 *", "UTC"),
            Err(Error::ImpossibleCalendar)
        ));
        let s = Schedule::parse("0 0 31 2 1", "UTC").unwrap();
        assert_eq!(
            find(&s, m("2026-02-01T00:00:00Z")).0,
            m("2026-02-02T00:00:00Z")
        );
        for bad in [
            "0 0 L * *",
            "0 0 2 * * *",
            "@daily",
            "*/0 * * * *",
            "0 25 * * *",
            ", * * * *",
            "1,,3 * * * *",
        ] {
            assert!(matches!(
                Schedule::parse(bad, "UTC"),
                Err(Error::InvalidPattern)
            ));
        }
    }
    #[test]
    fn sparse_schedule_skips_impossible_windows() {
        let s = Schedule::parse("0 0 29 2 *", "UTC").unwrap();
        let after = m("2096-03-01T00:00:00Z");
        let expected = m("2104-02-29T00:00:00Z");
        let (x, chunks) = find(&s, after);
        assert_eq!(x, expected);
        assert!(chunks < 25);
    }
    #[test]
    fn dst_and_dateline() {
        for (zone, expr, start, want) in [
            (
                "America/New_York",
                "30 1 * * *",
                "2026-11-01T04:00:00Z",
                "2026-11-01T05:30:00Z",
            ),
            (
                "America/New_York",
                "30 1 * * *",
                "2026-11-01T05:30:00Z",
                "2026-11-01T06:30:00Z",
            ),
            (
                "America/New_York",
                "30 2 * * *",
                "2026-03-08T05:00:00Z",
                "2026-03-09T06:30:00Z",
            ),
            (
                "Australia/Lord_Howe",
                "45 1 * * *",
                "2026-04-04T14:45:00Z",
                "2026-04-04T15:15:00Z",
            ),
            (
                "Pacific/Apia",
                "0 0 30 12 *",
                "2011-12-01T00:00:00Z",
                "2012-12-29T10:00:00Z",
            ),
            (
                "Pacific/Kiritimati",
                "0 0 1 1 *",
                "2026-12-01T00:00:00Z",
                "2026-12-31T10:00:00Z",
            ),
        ] {
            assert_eq!(
                find(&Schedule::parse(expr, zone).unwrap(), m(start)).0,
                m(want),
                "{zone}"
            );
        }
    }
    #[test]
    fn horizon_and_partial_are_not_impossible() {
        let s = Schedule::parse("0 0 29 2 *", "UTC").unwrap();
        let c = Cursor::strictly_after(m("2096-03-01T00:00:00Z")).unwrap();
        assert!(matches!(s.chunk(c).unwrap(), Search::Pending(_)));
        assert_eq!(
            s.chunk(Cursor {
                end: c.next + 2,
                ..c
            })
            .unwrap(),
            Search::HorizonReached(c.next + 1)
        );
    }
}
