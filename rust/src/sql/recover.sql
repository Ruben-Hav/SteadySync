UPDATE jobs SET state='pending',
    copy_lane=CASE WHEN next_source_usn > source_usn THEN 0 ELSE copy_lane END,
    expected_size=CASE WHEN next_source_usn > source_usn THEN NULL ELSE expected_size END,
    expected_modified_ticks=CASE WHEN next_source_usn > source_usn THEN NULL ELSE expected_modified_ticks END,
    partial_bytes=CASE WHEN next_source_usn > source_usn THEN 0 ELSE partial_bytes END,
    source_usn=MAX(source_usn,COALESCE(next_source_usn,source_usn)),
    next_source_usn=NULL, next_attempt_utc=NULL, updated_utc=$now
-- Files that were refused can be readable or gone by now.
WHERE state IN ('in_progress','failed');
