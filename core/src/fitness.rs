//! What the user logs about their body and their training: weight, measurements, and workouts.

use std::collections::BTreeMap;
use std::str::FromStr;

use jiff::civil::{Date, Time};
use rusqlite::types::Type;
use rusqlite::{Row, params};

use crate::store::{Store, StoreError};

/// A part of the body the user measures around.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Part {
    Neck,
    Shoulders,
    Chest,
    Arm,
    Waist,
    Hips,
    Thigh,
    Calf,
}

impl Part {
    pub const ALL: [Self; 8] = [
        Self::Neck,
        Self::Shoulders,
        Self::Chest,
        Self::Arm,
        Self::Waist,
        Self::Hips,
        Self::Thigh,
        Self::Calf,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Neck => "neck",
            Self::Shoulders => "shoulders",
            Self::Chest => "chest",
            Self::Arm => "arm",
            Self::Waist => "waist",
            Self::Hips => "hips",
            Self::Thigh => "thigh",
            Self::Calf => "calf",
        }
    }
}

impl FromStr for Part {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|part| part.as_str() == name)
            .ok_or_else(|| format!("{name:?} is not a body part"))
    }
}

/// One number about the body that the user keeps track of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    /// In pounds.
    Weight,
    /// Around a part of the body, in inches.
    Around(Part),
}

impl Metric {
    pub fn name(self) -> &'static str {
        match self {
            Self::Weight => "weight",
            Self::Around(part) => part.as_str(),
        }
    }

    pub fn unit(self) -> &'static str {
        match self {
            Self::Weight => "lb",
            Self::Around(_) => "in",
        }
    }

    /// The lowest and highest value that makes sense.
    pub fn limits(self) -> (f64, f64) {
        match self {
            Self::Weight => (50.0, 999.0),
            Self::Around(_) => (1.0, 120.0),
        }
    }

    /// The value of a typed number, to two decimals, or what is wrong with it.
    pub fn parse(self, typed: &str) -> Result<f64, String> {
        let (low, high) = self.limits();
        let value = typed.trim().parse::<f64>().map(|value| (value * 100.0).round() / 100.0);
        match value {
            Ok(value) if (low..=high).contains(&value) => Ok(value),
            _ => Err(format!(
                "{:?} is not a {} yet. Type a number from {low} to {high} {}.",
                typed.trim(),
                match self {
                    Self::Weight => "weight",
                    Self::Around(_) => "measurement",
                },
                self.unit()
            )),
        }
    }
}

/// The workout planned for one day of the week.
#[derive(Clone, Debug, PartialEq)]
pub struct Planned {
    pub name: String,
    pub at: Option<Time>,
}

/// The planned week, Monday first. A rest day is `None`.
pub type Week = [Option<Planned>; 7];

/// Everything logged so far.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Log {
    /// Pounds, by day.
    pub weights: BTreeMap<Date, f64>,
    /// Inches, by part and day.
    pub measurements: BTreeMap<Part, BTreeMap<Date, f64>>,
    pub plan: Week,
    /// The name of the workout done, by day.
    pub done: BTreeMap<Date, String>,
}

impl Log {
    /// The values of one metric, by day.
    pub fn values(&self, metric: Metric) -> &BTreeMap<Date, f64> {
        static NONE: BTreeMap<Date, f64> = BTreeMap::new();
        match metric {
            Metric::Weight => &self.weights,
            Metric::Around(part) => self.measurements.get(&part).unwrap_or(&NONE),
        }
    }
}

/// A time of day from what the user typed, such as `6:30 pm`, `6pm` or `18:30`. Nothing typed is `None`.
pub fn time_of_day(typed: &str) -> Result<Option<Time>, String> {
    let bare: String = typed
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_uppercase();
    if bare.is_empty() {
        return Ok(None);
    }
    ["%I:%M%p", "%I%p", "%H:%M"]
        .iter()
        .find_map(|format| Time::strptime(format, &bare).ok())
        .map(Some)
        .ok_or_else(|| format!("{:?} is not a time. Type one such as 6:30 PM.", typed.trim()))
}

fn parsed<T: FromStr>(row: &Row, column: usize) -> Result<T, StoreError>
where
    T::Err: ToString,
{
    let text: String = row.get(column)?;
    text.parse()
        .map_err(|error: T::Err| StoreError::FromSqlConversionFailure(column, Type::Text, error.to_string().into()))
}

impl Store {
    pub fn fitness_log(&self) -> Result<Log, StoreError> {
        let mut log = Log {
            weights: self
                .db
                .prepare("SELECT on_date, pounds FROM weights")?
                .query_map([], |row| Ok((parsed(row, 0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()?,
            done: self
                .db
                .prepare("SELECT on_date, name FROM workouts_done")?
                .query_map([], |row| Ok((parsed(row, 0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()?,
            ..Log::default()
        };
        let mut measured = self.db.prepare("SELECT part, on_date, inches FROM measurements")?;
        let mut rows = measured.query([])?;
        while let Some(row) = rows.next()? {
            log.measurements
                .entry(parsed(row, 0)?)
                .or_default()
                .insert(parsed(row, 1)?, row.get(2)?);
        }
        let mut planned = self.db.prepare("SELECT weekday, name, at FROM workout_plan")?;
        let mut rows = planned.query([])?;
        while let Some(row) = rows.next()? {
            // The schema keeps weekday from 1 to 7.
            let weekday: u8 = row.get(0)?;
            let at = match row.get_ref(2)? {
                rusqlite::types::ValueRef::Null => None,
                _ => Some(parsed(row, 2)?),
            };
            log.plan[usize::from(weekday) - 1] = Some(Planned { name: row.get(1)?, at });
        }
        Ok(log)
    }

    /// Writes the value of one metric on one day. `None` clears it.
    pub fn log_metric(&self, on: Date, metric: Metric, value: Option<f64>) -> Result<(), StoreError> {
        let day = on.to_string();
        match (metric, value) {
            (Metric::Weight, Some(pounds)) => self.db.execute(
                "INSERT INTO weights (on_date, pounds) VALUES (?1, ?2)
                 ON CONFLICT (on_date) DO UPDATE SET pounds = excluded.pounds",
                params![day, pounds],
            )?,
            (Metric::Weight, None) => self.db.execute("DELETE FROM weights WHERE on_date = ?1", [&day])?,
            (Metric::Around(part), Some(inches)) => self.db.execute(
                "INSERT INTO measurements (on_date, part, inches) VALUES (?1, ?2, ?3)
                 ON CONFLICT (on_date, part) DO UPDATE SET inches = excluded.inches",
                params![day, part.as_str(), inches],
            )?,
            (Metric::Around(part), None) => self.db.execute(
                "DELETE FROM measurements WHERE on_date = ?1 AND part = ?2",
                params![day, part.as_str()],
            )?,
        };
        Ok(())
    }

    /// Replaces the planned week.
    pub fn save_workout_plan(&mut self, week: &Week) -> Result<(), StoreError> {
        let write = self.db.transaction()?;
        write.execute("DELETE FROM workout_plan", [])?;
        for (weekday, planned) in (1..).zip(week) {
            if let Some(planned) = planned {
                write.execute(
                    "INSERT INTO workout_plan (weekday, name, at) VALUES (?1, ?2, ?3)",
                    params![weekday, planned.name, planned.at.map(|at| at.to_string())],
                )?;
            }
        }
        write.commit()
    }

    /// Records the workout done on a day. `None` takes the record back.
    pub fn log_workout(&self, on: Date, name: Option<&str>) -> Result<(), StoreError> {
        match name {
            Some(name) => self.db.execute(
                "INSERT INTO workouts_done (on_date, name) VALUES (?1, ?2)
                 ON CONFLICT (on_date) DO UPDATE SET name = excluded.name",
                params![on.to_string(), name],
            )?,
            None => self
                .db
                .execute("DELETE FROM workouts_done WHERE on_date = ?1", [on.to_string()])?,
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::{date, time};

    use super::*;

    #[test]
    fn a_log_survives_a_reopen_and_a_cleared_entry_is_gone() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("maverick.db");
        let (first, second) = (date(2026, 12, 25), date(2026, 12, 26));
        let mut week = Week::default();
        week[0] = Some(Planned {
            name: "Push".into(),
            at: Some(time(18, 30, 0, 0)),
        });
        week[6] = Some(Planned {
            name: "Run".into(),
            at: None,
        });
        {
            let mut store = Store::open(&path).unwrap();
            let (waist, neck) = (Metric::Around(Part::Waist), Metric::Around(Part::Neck));
            for (on, metric, value) in [
                (first, Metric::Weight, Some(182.0)),
                (first, Metric::Weight, Some(181.4)),
                (first, waist, Some(34.5)),
                (first, neck, Some(15.0)),
                (first, neck, None),
                (second, Metric::Weight, Some(181.0)),
                (second, Metric::Weight, None),
            ] {
                store.log_metric(on, metric, value).unwrap();
            }
            store.save_workout_plan(&Week::default()).unwrap();
            store.save_workout_plan(&week).unwrap();
            store.log_workout(first, Some("Push")).unwrap();
            store.log_workout(second, Some("Run")).unwrap();
            store.log_workout(second, None).unwrap();
        }
        let log = Store::open(&path).unwrap().fitness_log().unwrap();
        assert_eq!(log.weights, BTreeMap::from([(first, 181.4)]));
        assert_eq!(
            log.measurements,
            BTreeMap::from([(Part::Waist, BTreeMap::from([(first, 34.5)]))])
        );
        assert_eq!(log.plan, week);
        assert_eq!(log.done, BTreeMap::from([(first, "Push".to_owned())]));
    }

    #[test]
    fn the_schema_takes_every_body_part() {
        let scratch = tempfile::tempdir().unwrap();
        let store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        for part in Part::ALL {
            store
                .log_metric(date(2026, 12, 26), Metric::Around(part), Some(20.0))
                .unwrap();
        }
        assert_eq!(store.fitness_log().unwrap().measurements.len(), Part::ALL.len());
    }

    #[test]
    fn typed_numbers_must_be_plausible() {
        let waist = Metric::Around(Part::Waist);
        assert_eq!(Metric::Weight.parse("181.4"), Ok(181.4));
        assert_eq!(waist.parse("34.256"), Ok(34.26));
        for wrong in ["", "18", "1814", "0", "-181", "nan", "inf", "."] {
            assert!(Metric::Weight.parse(wrong).is_err(), "{wrong}");
        }
        assert!(waist.parse("0.001").is_err());
    }

    #[test]
    fn typed_times_come_in_the_usual_ways() {
        for typed in ["6:30 pm", "06:30PM", "18:30"] {
            assert_eq!(time_of_day(typed), Ok(Some(time(18, 30, 0, 0))), "{typed}");
        }
        assert_eq!(time_of_day("6 am"), Ok(Some(time(6, 0, 0, 0))));
        assert_eq!(time_of_day(""), Ok(None));
        for wrong in ["6", "25:00", "evening"] {
            assert!(time_of_day(wrong).is_err(), "{wrong}");
        }
    }
}
