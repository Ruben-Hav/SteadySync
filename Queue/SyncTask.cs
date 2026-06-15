namespace SteadySync.Queue;

public enum SyncAction { Upload, Delete }

public record SyncTask(string LocalPath, string? RemotePath, SyncAction Action);
