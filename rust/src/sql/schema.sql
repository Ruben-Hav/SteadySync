-- Compatible with src/SteadySync SQLite state and recovery semantics.
CREATE TABLE IF NOT EXISTS volumes (
    id INTEGER PRIMARY KEY,
    local_root TEXT NOT NULL UNIQUE,
    remote_root TEXT NOT NULL,
    volume_serial TEXT NOT NULL,
    filesystem TEXT NOT NULL,
    journal_id TEXT NOT NULL,
    next_usn INTEGER NOT NULL,
    mft_cursor TEXT NOT NULL DEFAULT '0',
    baseline_state TEXT NOT NULL DEFAULT 'pending',
    journal_gap INTEGER NOT NULL DEFAULT 0,
    copied_files INTEGER NOT NULL DEFAULT 0,
    copied_bytes INTEGER NOT NULL DEFAULT 0,
    skipped_locked INTEGER NOT NULL DEFAULT 0,
    failed_files INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    updated_utc TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS jobs (
    id INTEGER PRIMARY KEY,
    volume_id INTEGER NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
    source_key TEXT NOT NULL,
    file_reference TEXT,
    source_usn INTEGER NOT NULL,
    operation TEXT NOT NULL DEFAULT 'upsert',
    kind INTEGER NOT NULL,
    relative_path TEXT,
    state TEXT NOT NULL DEFAULT 'pending',
    priority INTEGER NOT NULL,
    expected_size INTEGER,
    expected_modified_ticks INTEGER,
    partial_bytes INTEGER NOT NULL DEFAULT 0,
    temporary_name TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_utc TEXT,
    last_error TEXT,
    created_utc TEXT NOT NULL,
    updated_utc TEXT NOT NULL,
    UNIQUE(volume_id, source_key, operation)
);
