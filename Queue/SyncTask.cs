namespace SteadySync.Queue;

public enum SyncAction { Upload, Delete }

// SkipRemoteCheck is set by the crawler, which has already compared local vs remote
// metadata and knows the file differs. It lets the uploader skip a redundant
// per-file remote stat (one SMB roundtrip). Watcher-originated tasks leave it false
// so the uploader still verifies before transferring.
public record SyncTask(string LocalPath, string? RemotePath, SyncAction Action, bool SkipRemoteCheck = false);
