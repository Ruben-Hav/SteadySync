using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading.Tasks;
using SteadySync.Throttle;

namespace SteadySync.Uploader;

public class SmbUploader
{
    private const int MaxAttempts = 3;
    private readonly Action<string> _logError;

    public SmbUploader(Action<string> logError)
    {
        _logError = logError;
    }

    public async Task DeleteAsync(string remotePath)
    {
        for (int attempt = 1; ; attempt++)
        {
            try
            {
                if (File.Exists(remotePath))
                {
                    File.Delete(remotePath);
                }
                else if (Directory.Exists(remotePath))
                {
                    Directory.Delete(remotePath, true);
                }
                return;
            }
            catch (Exception ex)
            {
                if (attempt >= MaxAttempts)
                {
                    _logError($"[DELETE ERROR] {remotePath} - {ex.Message} (gave up after {attempt} attempts)");
                    return;
                }
                await Task.Delay(TimeSpan.FromSeconds(Math.Pow(2, attempt))); // 2s, 4s
            }
        }
    }

    // skipRemoteCheck is passed by the crawler, which already compared metadata and
    // knows the file differs — so we avoid a redundant remote stat (one SMB roundtrip
    // per file). Watcher-driven tasks leave it false and are verified here.
    public async Task UploadAsync(string localPath, string remotePath, TokenBucket throttle, bool skipRemoteCheck = false)
    {
        var tempRemotePath = remotePath + ".syncing";

        for (int attempt = 1; ; attempt++)
        {
            try
            {
                if (!skipRemoteCheck && RemoteIsIdentical(localPath, remotePath)) return;

                var remoteDir = Path.GetDirectoryName(remotePath);
                if (!string.IsNullOrEmpty(remoteDir))
                {
                    Directory.CreateDirectory(remoteDir);
                }

                using (var source = new FileStream(localPath, FileMode.Open, FileAccess.Read, FileShare.ReadWrite))
                using (var dest = new FileStream(tempRemotePath, FileMode.Create, FileAccess.Write, FileShare.None))
                {
                    byte[] buffer = new byte[81920]; // 80 KB chunks
                    int bytesRead;
                    while ((bytesRead = await source.ReadAsync(buffer)) > 0)
                    {
                        await throttle.AcquireAsync(bytesRead);
                        await dest.WriteAsync(buffer, 0, bytesRead);
                    }
                }

                File.Move(tempRemotePath, remotePath, overwrite: true);

                var sourceInfo = new FileInfo(localPath);
                File.SetCreationTimeUtc(remotePath, sourceInfo.CreationTimeUtc);
                File.SetLastWriteTimeUtc(remotePath, sourceInfo.LastWriteTimeUtc);
                File.SetLastAccessTimeUtc(remotePath, sourceInfo.LastAccessTimeUtc);
                return;
            }
            catch (IOException ex) when (IsFileLocked(ex))
            {
                // The source is locked by another app (e.g. a running game). Per the
                // design, skip silently and let a later sweep retry — do NOT spin.
                _logError($"[LOCKED] {localPath}");
                TryDeleteTemp(tempRemotePath);
                return;
            }
            catch (Exception ex)
            {
                TryDeleteTemp(tempRemotePath);

                if (attempt >= MaxAttempts)
                {
                    _logError($"[ERROR] {localPath} - {ex.Message} (gave up after {attempt} attempts)");
                    return;
                }

                // Transient failure (NAS asleep, momentary disconnect). Back off and
                // retry rather than dropping the file until the next full crawl sweep.
                _logError($"[RETRY {attempt}] {localPath} - {ex.Message}");
                await Task.Delay(TimeSpan.FromSeconds(Math.Pow(2, attempt))); // 2s, 4s
            }
        }
    }

    private void TryDeleteTemp(string tempPath)
    {
        try
        {
            if (File.Exists(tempPath)) File.Delete(tempPath);
        }
        catch { /* best effort — the crawler's orphan sweep will catch leftovers */ }
    }

    private bool RemoteIsIdentical(string local, string remote)
    {
        if (!File.Exists(remote)) return false;

        var li = new FileInfo(local);
        var ri = new FileInfo(remote);

        return li.Length == ri.Length && li.LastWriteTimeUtc == ri.LastWriteTimeUtc;
    }

    private bool IsFileLocked(IOException exception)
    {
        int errorCode = Marshal.GetHRForException(exception) & ((1 << 16) - 1);
        return errorCode == 32 || errorCode == 33; // ERROR_SHARING_VIOLATION or ERROR_LOCK_VIOLATION
    }
}
