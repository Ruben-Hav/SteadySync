namespace SteadySync;

internal sealed class JournalCoalescer
{
    internal const int Capacity = 4096;
    // Named streams are outside the backup format. Permission changes remain
    // eligible because they can make a previously unreadable source recoverable.
    // Unknown flags and changes to contents, names or portable attributes survive.
    private const uint Irrelevant = 0x80000000u | 0x00000070u | 0x00200000u;
    private const uint OldNameOrDelete = 0x00001000u | 0x00000200u;

    internal static bool IsRelevant(uint reasons) => (reasons & ~(Irrelevant | OldNameOrDelete)) != 0;

    private readonly Dictionary<string, DiscoveredEntry> _window = new(StringComparer.Ordinal);

    internal static IEnumerable<DiscoveredEntry> Coalesce(IReadOnlyList<DiscoveredEntry> entries) => new JournalCoalescer().Process(entries);

    internal IEnumerable<DiscoveredEntry> Process(IReadOnlyList<DiscoveredEntry> entries)
    {
        _window.EnsureCapacity(Math.Min(entries.Count, Capacity));
        try
        {
            foreach (var entry in entries)
            {
                if (_window.TryGetValue(entry.SourceKey, out var previous))
                {
                    var latest = entry.SourceUsn >= previous.SourceUsn ? entry : previous;
                    var reasons = previous.Reason | entry.Reason;
                    var priority = Math.Max(previous.Priority, entry.Priority);
                    _window[entry.SourceKey] = latest.Reason == reasons && latest.Priority == priority
                        ? latest : latest with { Reason = reasons, Priority = priority };
                }
                else
                {
                    if (_window.Count == Capacity)
                    {
                        foreach (var pending in _window.Values)
                            if (IsRelevant(pending.Reason)) yield return pending;
                        _window.Clear();
                    }
                    _window.Add(entry.SourceKey, entry);
                }
            }
            foreach (var pending in _window.Values)
                if (IsRelevant(pending.Reason)) yield return pending;
        }
        finally { _window.Clear(); }
    }
}
