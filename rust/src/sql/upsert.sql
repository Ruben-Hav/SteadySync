INSERT INTO jobs (
    volume_id, source_key, file_reference, source_usn, operation, kind,
    relative_path, state, priority, created_utc, updated_utc)
VALUES ($volume, $key, $reference, $usn, 'upsert', $kind, $path, 'pending', $priority, $now, $now)
ON CONFLICT(volume_id, source_key, operation) DO UPDATE SET
    file_reference=excluded.file_reference,
    source_usn=CASE WHEN jobs.state='in_progress' THEN jobs.source_usn ELSE excluded.source_usn END,
    next_source_usn=CASE WHEN jobs.state='in_progress' AND excluded.source_usn > jobs.source_usn
        THEN MAX(COALESCE(jobs.next_source_usn,jobs.source_usn),excluded.source_usn)
        -- The full scan can find a moved folder just before the change journal does.
        WHEN jobs.state='in_progress' AND excluded.kind > jobs.kind
        THEN MAX(COALESCE(jobs.next_source_usn,0),excluded.source_usn+1)
        ELSE jobs.next_source_usn END,
    -- A moved folder (3) stays one when something else about it changes (2).
    kind=MAX(jobs.kind, excluded.kind),
    relative_path=COALESCE(excluded.relative_path, jobs.relative_path),
    state=CASE WHEN jobs.state='in_progress' OR excluded.source_usn=jobs.source_usn THEN jobs.state
        WHEN $quiet > 0 OR jobs.change_not_before_utc > $now THEN 'retry' ELSE 'pending' END,
    priority=MAX(jobs.priority, excluded.priority),
    copy_lane=CASE WHEN jobs.state='in_progress' OR excluded.source_usn=jobs.source_usn THEN jobs.copy_lane ELSE 0 END,
    expected_size=CASE WHEN jobs.state='in_progress' THEN jobs.expected_size WHEN excluded.source_usn > jobs.source_usn THEN NULL ELSE jobs.expected_size END,
    expected_modified_ticks=CASE WHEN jobs.state='in_progress' THEN jobs.expected_modified_ticks WHEN excluded.source_usn > jobs.source_usn THEN NULL ELSE jobs.expected_modified_ticks END,
    partial_bytes=CASE WHEN jobs.state='in_progress' THEN jobs.partial_bytes WHEN excluded.source_usn > jobs.source_usn THEN 0 ELSE jobs.partial_bytes END,
    temporary_name=jobs.temporary_name,
    attempts=CASE WHEN jobs.state='failed' AND excluded.source_usn > jobs.source_usn THEN 0 ELSE jobs.attempts END,
    next_attempt_utc=CASE WHEN jobs.state='in_progress' OR excluded.source_usn=jobs.source_usn THEN jobs.next_attempt_utc
        WHEN $quiet=0 THEN jobs.change_not_before_utc ELSE MAX(COALESCE(jobs.change_not_before_utc,''),MIN($until,
            strftime('%Y-%m-%dT%H:%M:%f',COALESCE(jobs.debounce_started_utc,$now),
                     '+' || $maximum || ' seconds') || '0000Z')) END,
    debounce_started_utc=CASE WHEN excluded.source_usn > jobs.source_usn
        THEN COALESCE(jobs.debounce_started_utc,$now) ELSE jobs.debounce_started_utc END,
    last_error=CASE WHEN excluded.source_usn=jobs.source_usn THEN jobs.last_error ELSE NULL END,
    updated_utc=excluded.updated_utc
WHERE excluded.source_usn >= jobs.source_usn;
