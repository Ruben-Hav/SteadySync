-- Compatible with src/SteadySync SQLite state and recovery semantics.
UPDATE jobs SET source_usn=next_source_usn,next_source_usn=NULL,
    state=CASE WHEN $quiet=0 AND ($success=1 OR NOT COALESCE(change_not_before_utc > $now,0)) THEN 'pending' ELSE 'retry' END,
    expected_size=NULL,expected_modified_ticks=NULL,partial_bytes=0,copy_lane=0,
    next_attempt_utc=CASE WHEN $quiet=0 THEN CASE WHEN $success=1 THEN NULL ELSE change_not_before_utc END ELSE
        MAX(CASE WHEN $success=1 THEN '' ELSE COALESCE(change_not_before_utc,'') END, MIN($until,
        strftime('%Y-%m-%dT%H:%M:%f',COALESCE(debounce_started_utc,$now),
                 '+' || $maximum || ' seconds') || '0000Z')) END,
    change_failures=CASE WHEN $success=1 THEN 0 ELSE change_failures END,
    change_not_before_utc=CASE WHEN $success=1 THEN NULL ELSE change_not_before_utc END,
    debounce_started_utc=COALESCE(debounce_started_utc,$now),updated_utc=$now
WHERE id=$id AND next_source_usn > source_usn;
