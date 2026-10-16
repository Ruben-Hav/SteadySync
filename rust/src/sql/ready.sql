-- Compatible with src/SteadySync SQLite state and recovery semantics.
SELECT id, volume_id, source_key, file_reference, source_usn, kind,
       relative_path, expected_size, expected_modified_ticks,
       partial_bytes, temporary_name, attempts, priority, copy_lane
FROM jobs WHERE volume_id=$volume AND state='pending' AND copy_lane=$lane
ORDER BY priority DESC, source_usn ASC, id ASC LIMIT 1;
