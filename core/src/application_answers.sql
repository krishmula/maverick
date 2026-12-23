-- An ID is never reused. Late edits from a closed or skipped tab cannot
-- recreate its answers or change a subsequent application to the same job.
CREATE TABLE application_drafts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    address TEXT NOT NULL UNIQUE,
    resume TEXT,
    transcript TEXT
) STRICT;

CREATE TABLE application_answers (
    draft_id INTEGER NOT NULL REFERENCES application_drafts(id) ON DELETE CASCADE,
    field TEXT NOT NULL,
    question TEXT NOT NULL,
    answer TEXT NOT NULL,
    source TEXT NOT NULL CHECK (source IN ('model', 'draft', 'manual', 'edited')),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (draft_id, field, question)
) STRICT;
