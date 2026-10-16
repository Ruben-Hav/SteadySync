-- Compatible with src/SteadySync SQLite state and recovery semantics.
CREATE TABLE IF NOT EXISTS queue_counts (
    volume_id INTEGER PRIMARY KEY REFERENCES volumes(id) ON DELETE CASCADE,
    pending INTEGER NOT NULL DEFAULT 0,retrying INTEGER NOT NULL DEFAULT 0,
    failed INTEGER NOT NULL DEFAULT 0,partial_bytes INTEGER NOT NULL DEFAULT 0,
    baseline_active INTEGER NOT NULL DEFAULT 0);

DELETE FROM queue_counts;

INSERT INTO queue_counts
SELECT v.id,
    SUM(CASE WHEN j.state IN ('pending','in_progress') THEN 1 ELSE 0 END),
    SUM(CASE WHEN j.state='retry' THEN 1 ELSE 0 END),
    SUM(CASE WHEN j.state='failed' THEN 1 ELSE 0 END),
    SUM(CASE WHEN j.state IN ('pending','retry','in_progress') THEN j.partial_bytes ELSE 0 END),
    SUM(CASE WHEN j.priority=10 AND j.state IN ('pending','retry','in_progress') THEN 1 ELSE 0 END)
FROM volumes v LEFT JOIN jobs j ON j.volume_id=v.id GROUP BY v.id;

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
