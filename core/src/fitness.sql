CREATE TABLE weights (
    on_date TEXT PRIMARY KEY,
    pounds REAL NOT NULL CHECK (pounds > 0)
) STRICT;

CREATE TABLE measurements (
    on_date TEXT NOT NULL,
    part TEXT NOT NULL
        CHECK (part IN ('neck', 'shoulders', 'chest', 'arm', 'waist', 'hips', 'thigh', 'calf')),
    inches REAL NOT NULL CHECK (inches > 0),
    PRIMARY KEY (on_date, part)
) STRICT;

-- One workout for each day of the week, Monday is 1. A rest day has no row.
CREATE TABLE workout_plan (
    weekday INTEGER PRIMARY KEY CHECK (weekday BETWEEN 1 AND 7),
    name TEXT NOT NULL,
    at TEXT
) STRICT;

-- The name is a copy, so a later change to the plan leaves past workouts as they were.
CREATE TABLE workouts_done (
    on_date TEXT PRIMARY KEY,
    name TEXT NOT NULL
) STRICT;
