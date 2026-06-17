using System.Threading.Channels;

namespace SteadySync.Queue;

public class UploadQueue
{
    public Channel<SyncTask> FastTrack { get; } = Channel.CreateBounded<SyncTask>(new BoundedChannelOptions(500)
    {
        FullMode = BoundedChannelFullMode.DropOldest
    });

    public Channel<SyncTask> SlowCrawl { get; } = Channel.CreateBounded<SyncTask>(new BoundedChannelOptions(100)
    {
        FullMode = BoundedChannelFullMode.Wait
    });
}
