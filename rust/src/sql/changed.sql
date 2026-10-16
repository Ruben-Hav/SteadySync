-- Compatible with src/SteadySync SQLite state and recovery semantics.
UPDATE jobs SET source_usn=MAX(source_usn,$usn,COALESCE(next_source_usn,source_usn)),
    next_source_usn=NULL, state=CASE WHEN $quiet=0 AND $cooldown=0 THEN 'pending' ELSE 'retry' END,
    expected_size=NULL,expected_modified_ticks=NULL,partial_bytes=0,temporary_name=NULL,copy_lane=0,
    next_attempt_utc=CASE WHEN $quiet=0 AND $cooldown=0 THEN NULL ELSE MAX($not_before,MIN($until,
        strftime('%Y-%m-%dT%H:%M:%f',COALESCE(debounce_started_utc,$now),
                 '+' || $maximum || ' seconds') || '0000Z')) END,
    change_failures=$failures,change_not_before_utc=NULLIF($not_before,''),
    debounce_started_utc=COALESCE(debounce_started_utc,$now),last_error=$error,updated_utc=$now
WHERE id=$id;
