using Microsoft.Data.Sqlite;
using System.Diagnostics;

namespace SteadySync;

internal sealed partial class StateStore : IDisposable
{
    internal const string ReadyJobSql = """
        SELECT id, volume_id, source_key, file_reference, source_usn, kind,
               relative_path, expected_size, expected_modified_ticks,
               partial_bytes, temporary_name, attempts, priority
        FROM jobs WHERE volume_id=$volume AND state='pending'
        ORDER BY priority DESC, source_usn ASC, id ASC LIMIT 1;
        """;

    private readonly SqliteConnection _connection;
    private readonly object _gate = new();
    private readonly AppConfig _config;
    private readonly Dictionary<string, SqliteCommand> _commands = new();
    private readonly Dictionary<long, ResolvedMetadata> _resolved = new();
    private readonly List<Completion> _completions = [];
    private readonly Stopwatch _flushClock = Stopwatch.StartNew();
    private readonly Dictionary<long, int> _journalClaims = new();
    private bool _hasCounters;
    private JournalCoalescer? _journalCoalescer;
    internal long ClaimTransactions { get; private set; }
    internal long JournalUpserts { get; private set; }

    private sealed record ResolvedMetadata(string Path, long Size, long Modified, string Temporary, long Partial);
    private sealed record Completion(long Id, long Volume, long Bytes, bool Copied, bool Locked);

    public StateStore(string path, bool readOnly = false, AppConfig? config = null)
    {
        _config = config ?? new AppConfig();
        if (!readOnly)
        {
            Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        }
        var builder = new SqliteConnectionStringBuilder
        {
            DataSource = path,
            Mode = readOnly ? SqliteOpenMode.ReadOnly : SqliteOpenMode.ReadWriteCreate,
            Cache = SqliteCacheMode.Private,
            Pooling = false
        };
        _connection = new SqliteConnection(builder.ConnectionString);
        _connection.Open();
    }

    public void InitializeReadOnly()
    {
        lock (_gate)
        {
            Execute("PRAGMA query_only=ON;");
            Execute("PRAGMA cache_size=-256;");
            Execute("PRAGMA mmap_size=0;");
            Execute("PRAGMA temp_store=FILE;");
            Execute("PRAGMA busy_timeout=5000;");
            _hasCounters = HasCounterTable();

        }
    }

    public void Initialize()
    {
        lock (_gate)
        {
            Execute("PRAGMA journal_mode=WAL;");
            Execute("PRAGMA synchronous=FULL;");
            Execute($"PRAGMA cache_size=-{_config.SqliteCacheMegabytes * 1024};");
            Execute("PRAGMA mmap_size=0;");
            Execute("PRAGMA temp_store=FILE;");
            Execute("PRAGMA foreign_keys=ON;");
            Execute("PRAGMA busy_timeout=5000;");

            Execute(
                """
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

                """);

            // Existing 2.0 databases are upgraded in place; no baseline is reset.
            EnsureColumn("next_source_usn", "INTEGER");
            EnsureColumn("debounce_started_utc", "TEXT");
            EnsureColumn("change_failures", "INTEGER NOT NULL DEFAULT 0");
            EnsureColumn("change_not_before_utc", "TEXT");
            Execute("""
                CREATE INDEX IF NOT EXISTS ix_jobs_pending_order
                    ON jobs(volume_id, priority DESC, source_usn, id) WHERE state='pending';
                CREATE INDEX IF NOT EXISTS ix_jobs_due
                    ON jobs(next_attempt_utc, id) WHERE state='retry';
                """);
            Execute("""
                UPDATE jobs SET state='pending',
                    expected_size=CASE WHEN next_source_usn > source_usn THEN NULL ELSE expected_size END,
                    expected_modified_ticks=CASE WHEN next_source_usn > source_usn THEN NULL ELSE expected_modified_ticks END,
                    partial_bytes=CASE WHEN next_source_usn > source_usn THEN 0 ELSE partial_bytes END,
                    temporary_name=CASE WHEN next_source_usn > source_usn THEN NULL ELSE temporary_name END,
                    source_usn=MAX(source_usn,COALESCE(next_source_usn,source_usn)),
                    next_source_usn=NULL, next_attempt_utc=NULL, updated_utc=$now
                WHERE state='in_progress';
                """, ("$now", UtcNow()));

            InitializeCounters();
            if (_config.KeepLegacyQueueIndex)
                Execute("CREATE INDEX IF NOT EXISTS ix_jobs_ready ON jobs(volume_id,state,priority DESC,next_attempt_utc,id);");
            else
                Execute("DROP INDEX IF EXISTS ix_jobs_ready;");

        }
    }

    public VolumeState EnsureVolume(MappingConfig mapping, string volumeSerial, string fileSystem, JournalInfo journal)
    {
        lock (_gate)
        {
            using var select = _connection.CreateCommand();
            select.CommandText = "SELECT * FROM volumes WHERE local_root=$local;";
            select.Parameters.AddWithValue("$local", mapping.Local);
            using var reader = select.ExecuteReader();
            if (reader.Read())
            {
                var existingSerial = reader.GetString(reader.GetOrdinal("volume_serial"));
                if (!existingSerial.Equals(volumeSerial, StringComparison.OrdinalIgnoreCase))
                {
                    throw new InvalidOperationException($"Volume identity changed for {mapping.Local}. Expected {existingSerial}, found {volumeSerial}. Refusing to reuse its state.");
                }

                var existing = ReadVolume(reader);
                reader.Close();
                using var update = _connection.CreateCommand();
                update.CommandText =
                    """
                    UPDATE volumes
                    SET remote_root=$remote, filesystem=$filesystem, updated_utc=$now
                    WHERE id=$id;
                    """;
                update.Parameters.AddWithValue("$remote", mapping.Remote);
                update.Parameters.AddWithValue("$filesystem", fileSystem);
                update.Parameters.AddWithValue("$now", UtcNow());
                update.Parameters.AddWithValue("$id", existing.Id);
                update.ExecuteNonQuery();
                return existing with { RemoteRoot = mapping.Remote, FileSystem = fileSystem };
            }

            reader.Close();
            using var insert = _connection.CreateCommand();
            insert.CommandText =
                """
                INSERT INTO volumes (
                    local_root, remote_root, volume_serial, filesystem, journal_id,
                    next_usn, mft_cursor, baseline_state, journal_gap, updated_utc)
                VALUES ($local, $remote, $serial, $filesystem, $journal, $next, '0', 'pending', 0, $now);
                SELECT last_insert_rowid();
                """;
            insert.Parameters.AddWithValue("$local", mapping.Local);
            insert.Parameters.AddWithValue("$remote", mapping.Remote);
            insert.Parameters.AddWithValue("$serial", volumeSerial);
            insert.Parameters.AddWithValue("$filesystem", fileSystem);
            insert.Parameters.AddWithValue("$journal", journal.JournalId.ToString());
            insert.Parameters.AddWithValue("$next", journal.NextUsn);
            insert.Parameters.AddWithValue("$now", UtcNow());
            var id = (long)(insert.ExecuteScalar() ?? throw new InvalidOperationException("Failed to create volume state."));
            if (_hasCounters) Execute("INSERT OR IGNORE INTO queue_counts(volume_id) VALUES ($id);", ("$id", id));
            return new VolumeState(id, mapping.Local, mapping.Remote, volumeSerial, fileSystem, journal.JournalId, journal.NextUsn, 0, "pending", false, 0, 0, 0, 0);

        }
    }

    public IReadOnlyList<VolumeState> GetVolumes()
    {
        lock (_gate)
        {
            var result = new List<VolumeState>();
            using var command = _connection.CreateCommand();
            command.CommandText = "SELECT * FROM volumes ORDER BY id;";
            using var reader = command.ExecuteReader();
            while (reader.Read()) result.Add(ReadVolume(reader));
            return result;

        }
    }

    public long GetActiveJobCount(long volumeId)
    {
        lock (_gate)
        {
            if (_hasCounters)
                return Convert.ToInt64(Prepared("SELECT pending+retrying FROM queue_counts WHERE volume_id=$volume;", null,
                    ("$volume", volumeId)).ExecuteScalar() ?? 0L);
            using var command = _connection.CreateCommand();
            command.CommandText = "SELECT COUNT(*) FROM jobs WHERE volume_id=$volume AND state IN ('pending','retry','in_progress');";
            command.Parameters.AddWithValue("$volume", volumeId);
            return (long)(command.ExecuteScalar() ?? 0L);

        }
    }

    public void PersistMftBatch(long volumeId, MftBatch batch, bool repair)
    {
        lock (_gate)
        {
            using var transaction = _connection.BeginTransaction();
            UpsertJobs(volumeId, batch.Entries, transaction);
            using var command = _connection.CreateCommand();
            command.Transaction = transaction;
            command.CommandText =
                """
                UPDATE volumes
                SET mft_cursor=$cursor,
                    baseline_state=$state,
                    journal_gap=CASE WHEN $clear_gap=1 THEN 0 ELSE journal_gap END,
                    updated_utc=$now,
                    last_error=NULL
                WHERE id=$id;
                """;
            command.Parameters.AddWithValue("$cursor", batch.NextCursor.ToString());
            command.Parameters.AddWithValue("$state", batch.Completed ? "complete" : repair ? "repair" : "running");
            command.Parameters.AddWithValue("$clear_gap", repair && batch.Completed ? 1 : 0);
            command.Parameters.AddWithValue("$now", UtcNow());
            command.Parameters.AddWithValue("$id", volumeId);
            command.ExecuteNonQuery();
            transaction.Commit();

        }
    }

    public void PersistJournalBatch(long volumeId, ulong journalId, JournalBatch batch)
    {
        lock (_gate)
        {
            using var transaction = _connection.BeginTransaction();
            UpsertJobs(volumeId, _config.JournalCoalescing
                ? (_journalCoalescer ??= new JournalCoalescer()).Process(batch.Entries) : batch.Entries, transaction, journal: true);
            using var command = _connection.CreateCommand();
            command.Transaction = transaction;
            command.CommandText =
                """
                UPDATE volumes
                SET journal_id=$journal,
                    next_usn=$next,
                    updated_utc=$now,
                    last_error=NULL
                WHERE id=$id;
                """;
            command.Parameters.AddWithValue("$journal", journalId.ToString());
            command.Parameters.AddWithValue("$next", batch.NextUsn);
            command.Parameters.AddWithValue("$now", UtcNow());
            command.Parameters.AddWithValue("$id", volumeId);
            command.ExecuteNonQuery();
            transaction.Commit();

        }
    }

    public PendingJob? ClaimNextJob(long volumeId) => ClaimNextJobs([volumeId], 1).FirstOrDefault();

    public IReadOnlyList<PendingJob> ClaimNextJobs(IReadOnlyList<long> volumeIds, int maxCount)
    {
        lock (_gate)
        {
            if (maxCount <= 0 || volumeIds.Count == 0) return [];
            var result = new List<PendingJob>(maxCount);
            using var transaction = _connection.BeginTransaction();
            ExecuteIn(transaction, """
                UPDATE jobs SET state='pending', next_attempt_utc=NULL
                WHERE id IN (SELECT id FROM jobs WHERE state='retry' AND next_attempt_utc <= $now
                             ORDER BY next_attempt_utc,id LIMIT 256);
                """, ("$now", UtcNow()));
            while (result.Count < maxCount)
            {
                var found = false;
                foreach (var volumeId in volumeIds)
                {
                    _journalClaims.TryGetValue(volumeId, out var journalClaims);
                    var reserveBaseline = _config.BaselineFairness && journalClaims >= 7;
                    var command = Prepared(reserveBaseline ? BaselineJobSql : ReadyJobSql, transaction, ("$volume", volumeId));
                    PendingJob? job;
                    if (reserveBaseline)
                    {
                        using var baselineReader = command.ExecuteReader();
                        if (!baselineReader.HasRows)
                        {
                            baselineReader.Close();
                            command = Prepared(ReadyJobSql, transaction, ("$volume", volumeId));
                        }
                    }
                    using (var reader = command.ExecuteReader())
                    {
                        job = reader.Read() ? new PendingJob(
                            reader.GetInt64(0), reader.GetInt64(1), reader.GetString(2),
                            reader.IsDBNull(3) ? null : reader.GetString(3), reader.GetInt64(4),
                            (JobKind)reader.GetInt32(5), reader.IsDBNull(6) ? null : reader.GetString(6),
                            reader.IsDBNull(7) ? null : reader.GetInt64(7),
                            reader.IsDBNull(8) ? null : reader.GetInt64(8), reader.GetInt64(9),
                            reader.IsDBNull(10) ? null : reader.GetString(10), reader.GetInt32(11), reader.GetInt32(12)) : null;
                    }
                    if (job is null) continue;
                    ExecuteIn(transaction, "UPDATE jobs SET state='in_progress', debounce_started_utc=NULL, updated_utc=$now WHERE id=$id;",
                        ("$now", UtcNow()), ("$id", job.Id));
                    result.Add(job);
                    _journalClaims[volumeId] = job.Priority == (int)JobPriority.Baseline ? 0 : Math.Min(7, journalClaims + 1);
                    found = true;
                    if (result.Count == maxCount) break;
                }
                if (!found) break;
            }
            transaction.Commit();
            if (result.Count != 0) ClaimTransactions++;
            return result;

        }
    }

    public void SetResolvedMetadata(long jobId, string relativePath, long size, long modifiedTicks, string temporaryName, long partialBytes)
    {
        lock (_gate)
        {
            // Small files need no metadata commit: their final completion is batched.
            // Large files persist metadata and offsets together after a durable flush.
            _resolved[jobId] = new(relativePath, size, modifiedTicks, temporaryName, partialBytes);

        }
    }

    public void UpdatePartial(long jobId, long partialBytes)
    {
        lock (_gate)
        {
            using var transaction = _connection.BeginTransaction();
            PersistResolved(jobId, transaction, partialBytes);
            ExecuteIn(transaction, "UPDATE jobs SET partial_bytes=$partial, updated_utc=$now WHERE id=$id;",
                ("$partial", partialBytes), ("$now", UtcNow()), ("$id", jobId));
            transaction.Commit();
            _resolved.Remove(jobId);

        }
    }

    public void CompleteJob(long jobId, long volumeId, long copiedBytes, bool copied)
    {
        lock (_gate)
        {
            _resolved.Remove(jobId);
            _completions.Add(new(jobId, volumeId, copiedBytes, copied, false));
            FlushCompletions(false);

        }
    }

    public void SkipLocked(long jobId, long volumeId)
    {
        lock (_gate)
        {
            _resolved.Remove(jobId);
            _completions.Add(new(jobId, volumeId, 0, false, true));
            FlushCompletions(false);

        }
    }

    public void RetryJob(long jobId, string error, TimeSpan delay)
    {
        lock (_gate)
        {
            using var transaction = _connection.BeginTransaction();
            PersistResolved(jobId, transaction);
            if (!RequeueSuccessor(jobId, transaction))
            {
                ExecuteIn(transaction, """
                    UPDATE jobs SET state='retry', attempts=attempts+1, next_attempt_utc=$next,
                                    last_error=$error, updated_utc=$now WHERE id=$id;
                    """, ("$next", DateTime.UtcNow.Add(delay).ToString("O")), ("$error", Limit(error)),
                    ("$now", UtcNow()), ("$id", jobId));
            }
            transaction.Commit();
            _resolved.Remove(jobId);

        }
    }

    public void FailJob(long jobId, long volumeId, string error)
    {
        lock (_gate)
        {
            using var transaction = _connection.BeginTransaction();
            if (!RequeueSuccessor(jobId, transaction))
            {
                ExecuteIn(transaction, """
                    UPDATE jobs SET state='failed', attempts=attempts+1,last_error=$error,updated_utc=$now WHERE id=$id;
                    """, ("$error", Limit(error)), ("$now", UtcNow()), ("$id", jobId));
                ExecuteIn(transaction, "UPDATE volumes SET failed_files=failed_files+1,updated_utc=$now WHERE id=$id;",
                    ("$now", UtcNow()), ("$id", volumeId));
            }
            transaction.Commit();
            _resolved.Remove(jobId);

        }
    }

    public void RequeueChanged(long jobId, long sourceUsn, string error)
    {
        lock (_gate)
        {
            var failures = Convert.ToInt32(Prepared("SELECT change_failures FROM jobs WHERE id=$id;", null,
                ("$id", jobId)).ExecuteScalar() ?? 0) + 1;
            var cooldown = _config.ChangedCopyCooldown && failures > 1
                ? Math.Min(_config.MaxChangedCopyCooldownSeconds,
                    (long)_config.ChangedCopyCooldownSeconds << Math.Min(failures - 2, 16)) : 0;
            var now = DateTime.UtcNow;
            var notBefore = cooldown > 0 ? now.AddSeconds(cooldown).ToString("O") : "";
            Execute("""
                UPDATE jobs SET source_usn=MAX(source_usn,$usn,COALESCE(next_source_usn,source_usn)),
                    next_source_usn=NULL, state=CASE WHEN $quiet=0 AND $cooldown=0 THEN 'pending' ELSE 'retry' END,
                    expected_size=NULL,expected_modified_ticks=NULL,partial_bytes=0,temporary_name=NULL,
                    next_attempt_utc=CASE WHEN $quiet=0 AND $cooldown=0 THEN NULL ELSE MAX($not_before,MIN($until,
                        strftime('%Y-%m-%dT%H:%M:%f',COALESCE(debounce_started_utc,$now),
                                 '+' || $maximum || ' seconds') || '0000Z')) END,
                    change_failures=$failures,change_not_before_utc=NULLIF($not_before,''),
                    debounce_started_utc=COALESCE(debounce_started_utc,$now),last_error=$error,updated_utc=$now
                WHERE id=$id;
                """, ("$usn", sourceUsn), ("$quiet", _config.ChangeDebounceSeconds),
                ("$until", now.AddSeconds(_config.ChangeDebounceSeconds).ToString("O")),
                ("$maximum", _config.MaxChangeDebounceSeconds), ("$error", Limit(error)),
                ("$now", now.ToString("O")), ("$id", jobId), ("$failures", failures),
                ("$cooldown", cooldown), ("$not_before", notBefore));
            _resolved.Remove(jobId);

        }
    }

    public void MarkJournalGap(long volumeId, string error) => Execute(
        "UPDATE volumes SET journal_gap=1, last_error=$error, updated_utc=$now WHERE id=$id;",
        ("$error", Limit(error)), ("$now", UtcNow()), ("$id", volumeId));

    public void StartRepair(long volumeId) => Execute(
        "UPDATE volumes SET mft_cursor='0', baseline_state='repair', updated_utc=$now WHERE id=$id;",
        ("$now", UtcNow()), ("$id", volumeId));

    public void SetVolumeError(long volumeId, string error) => Execute(
        "UPDATE volumes SET last_error=$error, updated_utc=$now WHERE id=$id;",
        ("$error", Limit(error)), ("$now", UtcNow()), ("$id", volumeId));

    public IReadOnlyList<VolumeStatus> GetStatus()
    {
        lock (_gate)
        {
            var result = new List<VolumeStatus>();
            using var command = _connection.CreateCommand();
            command.CommandText = _hasCounters ? CounterStatusSql :
                """
                SELECT v.local_root, v.remote_root, v.baseline_state, v.mft_cursor, v.next_usn,
                       v.journal_gap, v.copied_files, v.copied_bytes, v.skipped_locked,
                       v.failed_files, v.last_error, v.updated_utc,
                       SUM(CASE WHEN j.state IN ('pending','in_progress') THEN 1 ELSE 0 END),
                       SUM(CASE WHEN j.state='retry' THEN 1 ELSE 0 END),
                       SUM(CASE WHEN j.state='failed' THEN 1 ELSE 0 END),
                       SUM(CASE WHEN j.state IN ('pending','retry','in_progress') THEN j.partial_bytes ELSE 0 END)
                FROM volumes v
                LEFT JOIN jobs j ON j.volume_id=v.id
                GROUP BY v.id
                ORDER BY v.id;
                """;
            using var reader = command.ExecuteReader();
            while (reader.Read())
            {
                result.Add(new VolumeStatus(
                    reader.GetString(0), reader.GetString(1), reader.GetString(2),
                    ulong.Parse(reader.GetString(3)), reader.GetInt64(4), reader.GetInt64(5) != 0,
                    reader.IsDBNull(12) ? 0 : reader.GetInt64(12),
                    reader.IsDBNull(13) ? 0 : reader.GetInt64(13),
                    reader.IsDBNull(14) ? 0 : reader.GetInt64(14),
                    reader.GetInt64(6), reader.GetInt64(7),
                    reader.IsDBNull(15) ? 0 : reader.GetInt64(15),
                    reader.GetInt64(8), reader.GetInt64(9),
                    reader.IsDBNull(10) ? null : reader.GetString(10), reader.GetString(11)));
            }
            return result;

        }
    }

    public string? GetJobDiagnostic(string sourceKey)
    {
        lock (_gate)
        {
            using var command = _connection.CreateCommand();
            command.CommandText =
                """
                SELECT j.id, v.local_root, j.source_key, j.source_usn, j.state,
                       j.priority, j.attempts, j.relative_path, j.next_attempt_utc,
                       j.last_error
                FROM jobs j
                JOIN volumes v ON v.id=j.volume_id
                WHERE j.source_key LIKE $key
                ORDER BY j.id DESC
                LIMIT 1;
                """;
            command.Parameters.AddWithValue("$key", sourceKey);
            using var reader = command.ExecuteReader();
            if (!reader.Read()) return null;
            return $"id={reader.GetInt64(0)}, volume={reader.GetString(1)}, key={reader.GetString(2)}, " +
                   $"usn={reader.GetInt64(3)}, state={reader.GetString(4)}, priority={reader.GetInt32(5)}, " +
                   $"attempts={reader.GetInt32(6)}, path={(reader.IsDBNull(7) ? "<unresolved>" : reader.GetString(7))}, " +
                   $"next={(reader.IsDBNull(8) ? "<now>" : reader.GetString(8))}, " +
                   $"error={(reader.IsDBNull(9) ? "<none>" : reader.GetString(9))}";

        }
    }

    private void UpsertJobs(long volumeId, IEnumerable<DiscoveredEntry> entries, SqliteTransaction transaction, bool journal = false)
    {
        using var command = _connection.CreateCommand();
        command.Transaction = transaction;
        command.CommandText =
            """
            INSERT INTO jobs (
                volume_id, source_key, file_reference, source_usn, operation, kind,
                relative_path, state, priority, created_utc, updated_utc)
            VALUES ($volume, $key, $reference, $usn, 'upsert', $kind, $path, 'pending', $priority, $now, $now)
            ON CONFLICT(volume_id, source_key, operation) DO UPDATE SET
                file_reference=excluded.file_reference,
                source_usn=CASE WHEN jobs.state='in_progress' THEN jobs.source_usn ELSE excluded.source_usn END,
                next_source_usn=CASE WHEN jobs.state='in_progress' AND excluded.source_usn > jobs.source_usn
                    THEN MAX(COALESCE(jobs.next_source_usn,jobs.source_usn),excluded.source_usn)
                    ELSE jobs.next_source_usn END,
                kind=excluded.kind,
                relative_path=COALESCE(excluded.relative_path, jobs.relative_path),
                state=CASE WHEN jobs.state='in_progress' OR excluded.source_usn=jobs.source_usn THEN jobs.state
                    WHEN $quiet > 0 OR jobs.change_not_before_utc > $now THEN 'retry' ELSE 'pending' END,
                priority=MAX(jobs.priority, excluded.priority),
                expected_size=CASE WHEN jobs.state='in_progress' THEN jobs.expected_size WHEN excluded.source_usn > jobs.source_usn THEN NULL ELSE jobs.expected_size END,
                expected_modified_ticks=CASE WHEN jobs.state='in_progress' THEN jobs.expected_modified_ticks WHEN excluded.source_usn > jobs.source_usn THEN NULL ELSE jobs.expected_modified_ticks END,
                partial_bytes=CASE WHEN jobs.state='in_progress' THEN jobs.partial_bytes WHEN excluded.source_usn > jobs.source_usn THEN 0 ELSE jobs.partial_bytes END,
                temporary_name=CASE WHEN jobs.state='in_progress' THEN jobs.temporary_name WHEN excluded.source_usn > jobs.source_usn THEN NULL ELSE jobs.temporary_name END,
                next_attempt_utc=CASE WHEN jobs.state='in_progress' OR excluded.source_usn=jobs.source_usn THEN jobs.next_attempt_utc
                    WHEN $quiet=0 THEN jobs.change_not_before_utc ELSE MAX(COALESCE(jobs.change_not_before_utc,''),MIN($until,
                        strftime('%Y-%m-%dT%H:%M:%f',COALESCE(jobs.debounce_started_utc,$now),
                                 '+' || $maximum || ' seconds') || '0000Z')) END,
                debounce_started_utc=CASE WHEN excluded.source_usn > jobs.source_usn
                    THEN COALESCE(jobs.debounce_started_utc,$now) ELSE jobs.debounce_started_utc END,
                last_error=CASE WHEN excluded.source_usn=jobs.source_usn THEN jobs.last_error ELSE NULL END,
                updated_utc=excluded.updated_utc
            WHERE excluded.source_usn >= jobs.source_usn;
            """;
        command.Parameters.AddWithValue("$quiet", _config.ChangeDebounceSeconds);
        command.Parameters.AddWithValue("$maximum", _config.MaxChangeDebounceSeconds);
        command.Parameters.AddWithValue("$until", DateTime.UtcNow.AddSeconds(_config.ChangeDebounceSeconds).ToString("O"));
        var volume = command.Parameters.Add("$volume", SqliteType.Integer);
        var key = command.Parameters.Add("$key", SqliteType.Text);
        var reference = command.Parameters.Add("$reference", SqliteType.Text);
        var usn = command.Parameters.Add("$usn", SqliteType.Integer);
        var kind = command.Parameters.Add("$kind", SqliteType.Integer);
        var path = command.Parameters.Add("$path", SqliteType.Text);
        var priority = command.Parameters.Add("$priority", SqliteType.Integer);
        var now = command.Parameters.Add("$now", SqliteType.Text);
        volume.Value = volumeId;
        var timestamp = UtcNow();
        now.Value = timestamp;

        foreach (var entry in entries)
        {
            key.Value = entry.SourceKey;
            reference.Value = (object?)entry.FileReference ?? DBNull.Value;
            usn.Value = entry.SourceUsn;
            kind.Value = (int)entry.Kind;
            path.Value = (object?)entry.RelativePath ?? DBNull.Value;
            priority.Value = entry.Priority;
            command.ExecuteNonQuery();
            if (journal) JournalUpserts++;
        }
    }

    private static VolumeState ReadVolume(SqliteDataReader reader) => new(
        reader.GetInt64(reader.GetOrdinal("id")),
        reader.GetString(reader.GetOrdinal("local_root")),
        reader.GetString(reader.GetOrdinal("remote_root")),
        reader.GetString(reader.GetOrdinal("volume_serial")),
        reader.GetString(reader.GetOrdinal("filesystem")),
        ulong.Parse(reader.GetString(reader.GetOrdinal("journal_id"))),
        reader.GetInt64(reader.GetOrdinal("next_usn")),
        ulong.Parse(reader.GetString(reader.GetOrdinal("mft_cursor"))),
        reader.GetString(reader.GetOrdinal("baseline_state")),
        reader.GetInt64(reader.GetOrdinal("journal_gap")) != 0,
        reader.GetInt64(reader.GetOrdinal("copied_files")),
        reader.GetInt64(reader.GetOrdinal("copied_bytes")),
        reader.GetInt64(reader.GetOrdinal("skipped_locked")),
        reader.GetInt64(reader.GetOrdinal("failed_files")));

    private void DeleteJob(long jobId, SqliteTransaction transaction) =>
        ExecuteIn(transaction, "DELETE FROM jobs WHERE id=$id;", ("$id", jobId));

    private SqliteCommand Prepared(string sql, SqliteTransaction? transaction, params (string Name, object Value)[] parameters)
    {
        if (!_commands.TryGetValue(sql, out var command))
        {
            command = _connection.CreateCommand();
            command.CommandText = sql;
            _commands.Add(sql, command);
        }
        command.Transaction = transaction;
        foreach (var (name, value) in parameters)
        {
            if (command.Parameters.Contains(name)) command.Parameters[name].Value = value;
            else command.Parameters.AddWithValue(name, value);
        }
        return command;
    }

    private int ExecuteIn(SqliteTransaction? transaction, string sql, params (string Name, object Value)[] parameters) =>
        Prepared(sql, transaction, parameters).ExecuteNonQuery();

    private void Execute(string sql, params (string Name, object Value)[] parameters)
    {
        lock (_gate) ExecuteIn(null, sql, parameters);
    }

    private void EnsureColumn(string name, string type)
    {
        using var command = _connection.CreateCommand();
        command.CommandText = "PRAGMA table_info(jobs);";
        using var reader = command.ExecuteReader();
        var found = false;
        while (reader.Read()) found |= reader.GetString(1) == name;
        reader.Close();
        if (!found) Execute($"ALTER TABLE jobs ADD COLUMN {name} {type};");
    }

    private void PersistResolved(long id, SqliteTransaction transaction, long? partial = null)
    {
        if (!_resolved.TryGetValue(id, out var metadata)) return;
        ExecuteIn(transaction, """
            UPDATE jobs SET relative_path=$path,expected_size=$size,expected_modified_ticks=$modified,
                temporary_name=$temporary,partial_bytes=$partial,updated_utc=$now WHERE id=$id;
            """, ("$path", metadata.Path), ("$size", metadata.Size), ("$modified", metadata.Modified),
            ("$temporary", metadata.Temporary), ("$partial", partial ?? metadata.Partial),
            ("$now", UtcNow()), ("$id", id));
    }

    private bool RequeueSuccessor(long id, SqliteTransaction transaction, bool successful = false) => ExecuteIn(transaction, """
        UPDATE jobs SET source_usn=next_source_usn,next_source_usn=NULL,
            state=CASE WHEN $quiet=0 AND ($success=1 OR NOT COALESCE(change_not_before_utc > $now,0)) THEN 'pending' ELSE 'retry' END,
            expected_size=NULL,expected_modified_ticks=NULL,partial_bytes=0,temporary_name=NULL,
            next_attempt_utc=CASE WHEN $quiet=0 THEN CASE WHEN $success=1 THEN NULL ELSE change_not_before_utc END ELSE
                MAX(CASE WHEN $success=1 THEN '' ELSE COALESCE(change_not_before_utc,'') END, MIN($until,
                strftime('%Y-%m-%dT%H:%M:%f',COALESCE(debounce_started_utc,$now),
                         '+' || $maximum || ' seconds') || '0000Z')) END,
            change_failures=CASE WHEN $success=1 THEN 0 ELSE change_failures END,
            change_not_before_utc=CASE WHEN $success=1 THEN NULL ELSE change_not_before_utc END,
            debounce_started_utc=COALESCE(debounce_started_utc,$now),updated_utc=$now
        WHERE id=$id AND next_source_usn > source_usn;
        """, ("$id", id), ("$quiet", _config.ChangeDebounceSeconds),
        ("$until", DateTime.UtcNow.AddSeconds(_config.ChangeDebounceSeconds).ToString("O")),
        ("$maximum", _config.MaxChangeDebounceSeconds), ("$now", UtcNow()), ("$success", successful ? 1 : 0)) != 0;

    public void FlushCompletions(bool force = true)
    {
        lock (_gate)
        {
            if (_completions.Count == 0 || (!force && _completions.Count < _config.StateBatchSize &&
                _flushClock.ElapsedMilliseconds < _config.StateFlushMilliseconds)) return;
            using var transaction = _connection.BeginTransaction();
            var totals = new Dictionary<long, (long Files, long Bytes, long Locked)>();
            foreach (var completion in _completions)
            {
                if (!RequeueSuccessor(completion.Id, transaction, completion.Copied)) DeleteJob(completion.Id, transaction);
                if (completion.Copied || completion.Locked)
                {
                    totals.TryGetValue(completion.Volume, out var total);
                    totals[completion.Volume] = (total.Files + (completion.Copied ? 1 : 0), total.Bytes + completion.Bytes,
                        total.Locked + (completion.Locked ? 1 : 0));
                }
            }
            foreach (var (volume, total) in totals)
                ExecuteIn(transaction, """
                    UPDATE volumes SET copied_files=copied_files+$files,copied_bytes=copied_bytes+$bytes,
                        skipped_locked=skipped_locked+$locked,updated_utc=$now WHERE id=$id;
                    """, ("$files", total.Files), ("$bytes", total.Bytes), ("$locked", total.Locked),
                    ("$now", UtcNow()), ("$id", volume));
            transaction.Commit();
            _completions.Clear();
            _flushClock.Restart();

        }
    }

    public bool HasBufferedCompletions { get { lock (_gate) return _completions.Count != 0; } }

    private static string UtcNow() => DateTime.UtcNow.ToString("O");
    private static string Limit(string value) => value.Length <= 2_000 ? value : value[..2_000];
    public void Dispose()
    {
        lock (_gate)
        {
            FlushCompletions();
            foreach (var command in _commands.Values) command.Dispose();
            _connection.Dispose();

        }
    }
}
