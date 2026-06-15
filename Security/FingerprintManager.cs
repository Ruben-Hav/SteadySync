using System;
using System.IO;

namespace SteadySync.Security;

public static class FingerprintManager
{
    public static bool VerifyOrInitialize(string local, string remote)
    {
        try
        {
            var localIdPath = Path.Combine(local, ".steadysync_id");
            var remoteIdPath = Path.Combine(remote, ".steadysync_id");

            bool localExists = File.Exists(localIdPath);
            bool remoteExists = File.Exists(remoteIdPath);

            if (!localExists && !remoteExists)
            {
                Directory.CreateDirectory(remote);
                var newId = Guid.NewGuid().ToString();
                
                File.WriteAllText(localIdPath, newId);
                File.SetAttributes(localIdPath, File.GetAttributes(localIdPath) | FileAttributes.Hidden);

                File.WriteAllText(remoteIdPath, newId);
                File.SetAttributes(remoteIdPath, File.GetAttributes(remoteIdPath) | FileAttributes.Hidden);

                return true;
            }

            if (remoteExists && !localExists)
            {
                // Remote has data, local is fresh/empty/different drive! Danger!
                return false;
            }

            if (localExists && !remoteExists)
            {
                Directory.CreateDirectory(remote);
                File.Copy(localIdPath, remoteIdPath, true);
                File.SetAttributes(remoteIdPath, File.GetAttributes(remoteIdPath) | FileAttributes.Hidden);
                return true;
            }

            var localId = File.ReadAllText(localIdPath).Trim();
            var remoteId = File.ReadAllText(remoteIdPath).Trim();

            return localId == remoteId;
        }
        catch
        {
            // If we lack permissions to write the ID, or read it, we should fail safe.
            return false;
        }
    }
}
