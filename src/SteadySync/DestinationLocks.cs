namespace SteadySync;

// Different NTFS identities can temporarily resolve to the same pathname.
// Only active/waiting copies occupy this map, so it stays bounded by workers.
internal sealed class DestinationLocks
{
    private readonly object _gate = new();
    private readonly Dictionary<string, Entry> _entries = new(StringComparer.OrdinalIgnoreCase);
    private sealed class Entry
    {
        public readonly SemaphoreSlim Semaphore = new(1, 1);
        public int Users;
    }

    public async ValueTask<IDisposable> EnterAsync(string path, CancellationToken cancellationToken)
    {
        Entry entry;
        lock (_gate)
        {
            if (!_entries.TryGetValue(path, out entry!)) _entries.Add(path, entry = new Entry());
            entry.Users++;
        }
        try
        {
            await entry.Semaphore.WaitAsync(cancellationToken);
            return new Lease(this, path, entry);
        }
        catch
        {
            RemoveUser(path, entry);
            throw;
        }
    }

    private void RemoveUser(string path, Entry entry)
    {
        lock (_gate)
        {
            if (--entry.Users == 0)
            {
                _entries.Remove(path);
                entry.Semaphore.Dispose();
            }
        }
    }

    private sealed class Lease(DestinationLocks owner, string path, Entry entry) : IDisposable
    {
        public void Dispose()
        {
            entry.Semaphore.Release();
            owner.RemoveUser(path, entry);
        }
    }
}
