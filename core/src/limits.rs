//! The limits the user sets on which postings Maverick takes in and how many tabs wait on them.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Kept in `limits.json`, next to the database and the answers file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// The most application tabs open at once, filling or waiting on the user. Past it no new form
    /// opens until the user submits or closes one, so a long queue cannot swamp Chrome.
    pub open_tabs: usize,
    /// How many days back intake looks for listings.
    pub listing_days: i64,
    /// A posting that requires at least this many years of experience is skipped.
    pub skip_years: u8,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            open_tabs: 8,
            listing_days: 3,
            skip_years: 5,
        }
    }
}

impl Limits {
    const OPEN_TABS: [usize; 9] = [2, 4, 6, 8, 10, 15, 20, 30, 50];
    const LISTING_DAYS: [i64; 7] = [1, 2, 3, 5, 7, 14, 30];
    const SKIP_YEARS: [u8; 10] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];

    fn file(beside: &Path) -> PathBuf {
        beside.with_file_name("limits.json")
    }

    /// The limits saved next to `beside`, or the defaults when there are none or they cannot be read.
    pub fn load(beside: &Path) -> Self {
        std::fs::read(Self::file(beside))
            .ok()
            .and_then(|saved| serde_json::from_slice(&saved).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, beside: &Path) -> std::io::Result<()> {
        std::fs::write(Self::file(beside), serde_json::to_vec_pretty(self)?)
    }

    pub fn step_open_tabs(&mut self, up: bool) {
        self.open_tabs = step(&Self::OPEN_TABS, self.open_tabs, up);
    }

    pub fn step_listing_days(&mut self, up: bool) {
        self.listing_days = step(&Self::LISTING_DAYS, self.listing_days, up);
    }

    pub fn step_skip_years(&mut self, up: bool) {
        self.skip_years = step(&Self::SKIP_YEARS, self.skip_years, up);
    }
}

/// The next choice above or below `from`, or `from` itself at either end.
fn step<T: Copy + PartialOrd>(choices: &[T], from: T, up: bool) -> T {
    let next = if up {
        choices.iter().find(|choice| **choice > from)
    } else {
        choices.iter().rev().find(|choice| **choice < from)
    };
    next.copied().unwrap_or(from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_step_through_their_choices_and_survive_a_restart() {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let mut limits = Limits::load(&database);
        assert_eq!(limits, Limits::default());

        limits.step_open_tabs(true);
        limits.step_listing_days(true);
        limits.step_skip_years(false);
        for _ in 0..20 {
            limits.step_skip_years(false);
        }
        assert_eq!((limits.open_tabs, limits.listing_days, limits.skip_years), (10, 5, 1));
        limits.save(&database).unwrap();
        // The answers file sits in the same directory, so scoring reads the same limits.
        assert_eq!(Limits::load(&scratch.path().join("answers.json")), limits);
    }
}
