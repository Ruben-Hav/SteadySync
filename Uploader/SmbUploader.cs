using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading.Tasks;
using SteadySync.Throttle;

namespace SteadySync.Uploader;

public class SmbUploader
{
    private readonly Action<string> _logError;

    public SmbUploader(Action<string> logError)
    {
        _logError = logError;
    }

    public async Task DeleteAsync(string remotePath)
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
        }
        catch (Exception ex)
        {
            _logError($"[DELETE ERROR] {remotePath} - {ex.Message}");
        }
    }

    public async Task UploadAsync(string localPath, string remotePath, TokenBucket throttle)
    {
        try
        {
            if (RemoteIsIdentical(localPath, remotePath)) return;

            var remoteDir = Path.GetDirectoryName(remotePath);
            if (!string.IsNullOrEmpty(remoteDir))
            {
                Directory.CreateDirectory(remoteDir);
            }

            var tempRemotePath = remotePath + ".syncing";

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
        }
        catch (IOException ex) when (IsFileLocked(ex))
        {
            _logError($"[LOCKED] {localPath}");
        }
        catch (Exception ex)
        {
            _logError($"[ERROR] {localPath} - {ex.Message}");
        }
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
