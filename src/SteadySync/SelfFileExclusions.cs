namespace SteadySync;

// Only exact identities of our open local state/log files are learned. Rename,
// deletion and journal gaps invalidate them; user directories are never cached.
internal sealed class SelfFileExclusions
{
    private readonly HashSet<string> _ids = new(StringComparer.Ordinal);

    internal SelfFileExclusions(string root, IEnumerable<string> paths)
    {
        foreach (var path in paths.Take(8))
        {
            if (!string.Equals(Path.GetPathRoot(path), Path.GetPathRoot(root), StringComparison.OrdinalIgnoreCase)) continue;
            using var handle = WindowsNative.CreateFileW(path, WindowsNative.FileReadAttributes,
                WindowsNative.ShareRead | WindowsNative.ShareWrite | WindowsNative.ShareDelete, IntPtr.Zero,
                WindowsNative.OpenExisting, WindowsNative.FileFlagBackupSemantics, IntPtr.Zero);
            if (!handle.IsInvalid && WindowsNative.GetFileInformationByHandle(handle, out var info))
                _ids.Add((((ulong)info.IndexHigh << 32) | info.IndexLow).ToString("X16"));
        }
    }

    internal bool Contains(string reference, uint reasons)
    {
        // A renamed parent directory can move an identity outside the configured
        // self paths without producing a rename record for each child.
        if ((reasons & 0x00003000u) != 0) { _ids.Clear(); return false; }
        if ((reasons & 0x00000200u) != 0) { _ids.Remove(reference); return false; }
        return _ids.Contains(reference);
    }

    internal void Clear() => _ids.Clear();
}
