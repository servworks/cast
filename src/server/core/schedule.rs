use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    pub name: String,
    pub cron: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

pub struct Cron {
    fields: [Vec<bool>; 5],
    any_day: (bool, bool),
}

const RANGES: [(u32, u32); 5] = [(0, 59), (0, 23), (1, 31), (1, 12), (0, 6)];

fn field(text: &str, (low, high): (u32, u32)) -> Result<Vec<bool>> {
    let mut allowed = vec![false; high as usize + 1];
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<u32>().context("invalid cron step")?),
            None => (part, 1),
        };
        ensure!(step >= 1, "cron steps must be positive");
        let (start, end) = if range == "*" {
            (low, high)
        } else if let Some((start, end)) = range.split_once('-') {
            (start.parse()?, end.parse()?)
        } else {
            let value: u32 = range.parse().context("invalid cron value")?;
            (value, if part.contains('/') { high } else { value })
        };
        let end = if high == 6 && end == 7 { 6 } else { end };
        let start = if high == 6 && start == 7 { 0 } else { start };
        ensure!(
            low <= start && start <= end && end <= high,
            "cron value out of range in {text:?}"
        );
        for value in (start..=end).step_by(step as usize) {
            allowed[value as usize] = true;
        }
    }
    Ok(allowed)
}

impl Cron {
    pub fn parse(text: &str) -> Result<Self> {
        let parts: Vec<_> = text.split_whitespace().collect();
        ensure!(
            parts.len() == 5,
            "cron needs five fields: minute hour day month weekday"
        );
        let mut fields: [Vec<bool>; 5] = Default::default();
        for (index, part) in parts.iter().enumerate() {
            fields[index] = field(part, RANGES[index])?;
        }
        Ok(Self {
            fields,
            any_day: (parts[2] == "*", parts[4] == "*"),
        })
    }

    pub fn matches(&self, minute: i64) -> bool {
        let days = minute.div_euclid(1440);
        let within = minute.rem_euclid(1440);
        let (hour, minute) = ((within / 60) as usize, (within % 60) as usize);
        let (_, month, day) = civil(days);
        let weekday = (days + 4).rem_euclid(7) as usize;
        let day_matches = match self.any_day {
            (true, true) => true,
            (false, true) => self.fields[2][day],
            (true, false) => self.fields[4][weekday],
            (false, false) => self.fields[2][day] || self.fields[4][weekday],
        };
        self.fields[0][minute] && self.fields[1][hour] && self.fields[3][month] && day_matches
    }

    pub fn latest(&self, after: i64, until: i64) -> Option<i64> {
        (after + 1..=until)
            .rev()
            .find(|minute| self.matches(*minute))
    }

    /// Finds the earliest matching UTC minute strictly after `after` within the next 4 years.
    pub fn next(&self, after: i64) -> Option<i64> {
        let mut cursor = after + 1;
        let limit = after + 4 * 366 * 1440;
        while cursor <= limit {
            let days = cursor.div_euclid(1440);
            let within = cursor.rem_euclid(1440);
            let (_, month, day) = civil(days);
            if !self.fields[3][month] {
                cursor = (days + 1) * 1440;
                continue;
            }
            let weekday = (days + 4).rem_euclid(7) as usize;
            let day_matches = match self.any_day {
                (true, true) => true,
                (false, true) => self.fields[2][day],
                (true, false) => self.fields[4][weekday],
                (false, false) => self.fields[2][day] || self.fields[4][weekday],
            };
            if !day_matches {
                cursor = (days + 1) * 1440;
                continue;
            }
            let hour = (within / 60) as usize;
            if !self.fields[1][hour] {
                cursor = days * 1440 + (hour as i64 + 1) * 60;
                continue;
            }
            let min = (within % 60) as usize;
            if self.fields[0][min] {
                return Some(cursor);
            }
            cursor += 1;
        }
        None
    }
}

fn civil(days: i64) -> (i64, usize, usize) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as usize;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as usize;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

pub fn validate(schedules: &[Schedule], inputs: &[Input]) -> Result<()> {
    ensure!(
        schedules.len() <= 32 && inputs.len() <= 32,
        "at most 32 schedules and 32 inputs"
    );
    let mut names = std::collections::HashSet::new();
    for schedule in schedules {
        crate::server::core::repo_config::validate_recipe_name(&schedule.name)?;
        ensure!(
            names.insert(&schedule.name),
            "duplicate schedule {}",
            schedule.name
        );
        Cron::parse(&schedule.cron).with_context(|| format!("schedule {}", schedule.name))?;
    }
    let mut names = std::collections::HashSet::new();
    for input in inputs {
        crate::server::core::repo_config::validate_recipe_name(&input.name)?;
        ensure!(names.insert(&input.name), "duplicate input {}", input.name);
        ensure!(
            input
                .default
                .as_ref()
                .is_none_or(|value| value.len() <= 4096)
                && input.description.len() <= 1024,
            "input {} default or description is too long",
            input.name
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minute(year: i64, month: i64, day: i64, hour: i64, minute: i64) -> i64 {
        let (y, m) = if month <= 2 {
            (year - 1, month + 9)
        } else {
            (year, month - 3)
        };
        let era = y.div_euclid(400);
        let yoe = y.rem_euclid(400);
        let doy = (153 * m + 2) / 5 + day - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        days * 1440 + hour * 60 + minute
    }

    #[test]
    fn cron_fields_match_calendar_minutes() -> Result<()> {
        let nightly = Cron::parse("17 3 * * *")?;
        assert!(nightly.matches(minute(2026, 11, 16, 3, 17)));
        assert!(!nightly.matches(minute(2026, 11, 16, 3, 18)));
        let weekdays = Cron::parse("*/15 9-17 * * 1-5")?;
        assert!(weekdays.matches(minute(2026, 11, 16, 9, 45)));
        assert!(!weekdays.matches(minute(2026, 11, 15, 9, 45)));
        let monthly = Cron::parse("0 0 1 * *")?;
        assert!(monthly.matches(minute(2026, 12, 1, 0, 0)));
        assert_eq!(
            nightly.latest(minute(2026, 11, 16, 0, 0), minute(2026, 11, 17, 0, 0)),
            Some(minute(2026, 11, 16, 3, 17))
        );
        assert_eq!(
            nightly.latest(minute(2026, 11, 16, 3, 17), minute(2026, 11, 16, 4, 0)),
            None
        );
        for bad in [
            "* * * *",
            "60 * * * *",
            "* * * * 8",
            "a * * * *",
            "*/0 * * * *",
        ] {
            assert!(Cron::parse(bad).is_err(), "{bad}");
        }
        Ok(())
    }
}
