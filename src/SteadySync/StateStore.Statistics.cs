namespace SteadySync;

internal sealed partial class StateStore
{
    private const string BaselineJobSql = """
        SELECT id,volume_id,source_key,file_reference,source_usn,kind,relative_path,
               expected_size,expected_modified_ticks,partial_bytes,temporary_name,attempts,priority
        FROM jobs WHERE volume_id=$volume AND state='pending' AND priority=10
        ORDER BY source_usn,id LIMIT 1;
        """;

    private const string CounterStatusSql = """
        SELECT v.local_root,v.remote_root,v.baseline_state,v.mft_cursor,v.next_usn,
               v.journal_gap,v.copied_files,v.copied_bytes,v.skipped_locked,v.failed_files,v.last_error,v.updated_utc,
               COALESCE(q.pending,0),COALESCE(q.retrying,0),COALESCE(q.failed,0),COALESCE(q.partial_bytes,0)
        FROM volumes v LEFT JOIN queue_counts q ON q.volume_id=v.id ORDER BY v.id;
        """;

    private bool HasCounterTable() => Convert.ToInt64(Prepared(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='queue_counts';", null).ExecuteScalar()) != 0;

    private void InitializeCounters()
    {
        // These counters participate in the job's own transaction, including rollback.
        // A startup reconciliation also covers upgrades and manual offline repairs.
        Execute("DROP TRIGGER IF EXISTS jobs_count_insert; DROP TRIGGER IF EXISTS jobs_count_update; DROP TRIGGER IF EXISTS jobs_count_delete; DROP TRIGGER IF EXISTS volumes_count_insert;");
        if (!_config.QueueCounters) { _hasCounters = false; return; }
        Execute("""
            CREATE TABLE IF NOT EXISTS queue_counts (
                volume_id INTEGER PRIMARY KEY REFERENCES volumes(id) ON DELETE CASCADE,
                pending INTEGER NOT NULL DEFAULT 0,retrying INTEGER NOT NULL DEFAULT 0,
                failed INTEGER NOT NULL DEFAULT 0,partial_bytes INTEGER NOT NULL DEFAULT 0,
                baseline_active INTEGER NOT NULL DEFAULT 0);
            """);
        using (var transaction = _connection.BeginTransaction())
        {
            ExecuteIn(transaction, "DELETE FROM queue_counts;");
            ExecuteIn(transaction, """
                INSERT INTO queue_counts
                SELECT v.id,
                    SUM(CASE WHEN j.state IN ('pending','in_progress') THEN 1 ELSE 0 END),
                    SUM(CASE WHEN j.state='retry' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN j.state='failed' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN j.state IN ('pending','retry','in_progress') THEN j.partial_bytes ELSE 0 END),
                    SUM(CASE WHEN j.priority=10 AND j.state IN ('pending','retry','in_progress') THEN 1 ELSE 0 END)
                FROM volumes v LEFT JOIN jobs j ON j.volume_id=v.id GROUP BY v.id;
                """);
            transaction.Commit();
        }
        Execute("""
            CREATE TRIGGER volumes_count_insert AFTER INSERT ON volumes BEGIN
                INSERT INTO queue_counts(volume_id) VALUES (NEW.id);
            END;
            CREATE TRIGGER jobs_count_insert AFTER INSERT ON jobs BEGIN
                UPDATE queue_counts SET
                    pending=pending+(NEW.state IN ('pending','in_progress')),
                    retrying=retrying+(NEW.state='retry'),failed=failed+(NEW.state='failed'),
                    partial_bytes=partial_bytes+CASE WHEN NEW.state IN ('pending','retry','in_progress') THEN NEW.partial_bytes ELSE 0 END,
                    baseline_active=baseline_active+(NEW.priority=10 AND NEW.state IN ('pending','retry','in_progress'))
                WHERE volume_id=NEW.volume_id;
            END;
            CREATE TRIGGER jobs_count_delete AFTER DELETE ON jobs BEGIN
                UPDATE queue_counts SET
                    pending=pending-(OLD.state IN ('pending','in_progress')),
                    retrying=retrying-(OLD.state='retry'),failed=failed-(OLD.state='failed'),
                    partial_bytes=partial_bytes-CASE WHEN OLD.state IN ('pending','retry','in_progress') THEN OLD.partial_bytes ELSE 0 END,
                    baseline_active=baseline_active-(OLD.priority=10 AND OLD.state IN ('pending','retry','in_progress'))
                WHERE volume_id=OLD.volume_id;
            END;
            CREATE TRIGGER jobs_count_update AFTER UPDATE OF state,priority,partial_bytes,volume_id ON jobs
            WHEN (CASE OLD.state WHEN 'in_progress' THEN 'pending' ELSE OLD.state END)
                    !=(CASE NEW.state WHEN 'in_progress' THEN 'pending' ELSE NEW.state END)
                OR (OLD.priority=10)!=(NEW.priority=10) OR OLD.partial_bytes!=NEW.partial_bytes OR OLD.volume_id!=NEW.volume_id
            BEGIN
                UPDATE queue_counts SET
                    pending=pending-(OLD.state IN ('pending','in_progress')),
                    retrying=retrying-(OLD.state='retry'),failed=failed-(OLD.state='failed'),
                    partial_bytes=partial_bytes-CASE WHEN OLD.state IN ('pending','retry','in_progress') THEN OLD.partial_bytes ELSE 0 END,
                    baseline_active=baseline_active-(OLD.priority=10 AND OLD.state IN ('pending','retry','in_progress'))
                WHERE volume_id=OLD.volume_id AND OLD.volume_id!=NEW.volume_id;
                UPDATE queue_counts SET
                    pending=pending+(NEW.state IN ('pending','in_progress'))-CASE WHEN OLD.volume_id=NEW.volume_id THEN (OLD.state IN ('pending','in_progress')) ELSE 0 END,
                    retrying=retrying+(NEW.state='retry')-CASE WHEN OLD.volume_id=NEW.volume_id THEN (OLD.state='retry') ELSE 0 END,
                    failed=failed+(NEW.state='failed')-CASE WHEN OLD.volume_id=NEW.volume_id THEN (OLD.state='failed') ELSE 0 END,
                    partial_bytes=partial_bytes+CASE WHEN NEW.state IN ('pending','retry','in_progress') THEN NEW.partial_bytes ELSE 0 END
                        -CASE WHEN OLD.volume_id=NEW.volume_id AND OLD.state IN ('pending','retry','in_progress') THEN OLD.partial_bytes ELSE 0 END,
                    baseline_active=baseline_active+(NEW.priority=10 AND NEW.state IN ('pending','retry','in_progress'))
                        -CASE WHEN OLD.volume_id=NEW.volume_id THEN (OLD.priority=10 AND OLD.state IN ('pending','retry','in_progress')) ELSE 0 END
                WHERE volume_id=NEW.volume_id;
            END;
            """);
        _hasCounters = true;
    }

    public long GetBaselineJobCount(long volumeId)
    {
        lock (_gate)
            return Convert.ToInt64(Prepared(_hasCounters
                ? "SELECT baseline_active FROM queue_counts WHERE volume_id=$volume;"
                : "SELECT COUNT(*) FROM jobs WHERE volume_id=$volume AND priority=10 AND state IN ('pending','retry','in_progress');",
                null, ("$volume", volumeId)).ExecuteScalar() ?? 0L);
    }

    public void ReleaseClaims(IEnumerable<PendingJob> jobs)
    {
        lock (_gate)
        {
            using var transaction = _connection.BeginTransaction();
            var deferredBaseline = new HashSet<long>();
            foreach (var job in jobs)
            {
                if (job.Priority == (int)JobPriority.Baseline) deferredBaseline.Add(job.VolumeId);
                if (!RequeueSuccessor(job.Id, transaction))
                    ExecuteIn(transaction, "UPDATE jobs SET state='pending',updated_utc=$now WHERE id=$id AND state='in_progress';",
                        ("$now", UtcNow()), ("$id", job.Id));
            }
            transaction.Commit();
            // Expired lookahead must not spend a baseline's fair-dispatch turn.
            foreach (var volume in deferredBaseline) _journalClaims[volume] = 7;
        }
    }
}
