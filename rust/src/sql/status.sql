-- Compatible with src/SteadySync SQLite state and recovery semantics.
SELECT v.local_root,v.remote_root,v.baseline_state,v.mft_cursor,v.next_usn,
       v.journal_gap,v.copied_files,v.copied_bytes,v.skipped_locked,v.failed_files,v.last_error,v.updated_utc,
       COALESCE(q.pending,0),COALESCE(q.retrying,0),COALESCE(q.failed,0),COALESCE(q.partial_bytes,0)
FROM volumes v LEFT JOIN queue_counts q ON q.volume_id=v.id ORDER BY v.id;
