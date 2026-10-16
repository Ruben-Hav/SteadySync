namespace SteadySync;

// Cache successful creation only; missing-parent failures invalidate entries.
internal sealed class DestinationDirectories(int capacity)
{
    private readonly object _gate = new();
    private readonly Dictionary<string, LinkedListNode<string>> _entries = new(StringComparer.OrdinalIgnoreCase);
    private readonly LinkedList<string> _recent = new();

    public void Ensure(string path)
    {
        lock (_gate)
        {
            if (_entries.TryGetValue(path, out var existing))
            {
                _recent.Remove(existing);
                _recent.AddFirst(existing);
                return;
            }
        }
        Directory.CreateDirectory(path);
        if (capacity == 0) return;
        lock (_gate)
        {
            if (_entries.ContainsKey(path)) return;
            _entries.Add(path, _recent.AddFirst(path));
            if (_entries.Count > capacity)
            {
                var oldest = _recent.Last!;
                _entries.Remove(oldest.Value);
                _recent.RemoveLast();
            }
        }
    }

    public void Invalidate(string path)
    {
        lock (_gate)
        {
            if (_entries.Remove(path, out var entry)) _recent.Remove(entry);
        }
    }

    internal int Count { get { lock (_gate) return _entries.Count; } }
}
