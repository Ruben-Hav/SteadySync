using Microsoft.Win32.SafeHandles;

namespace SteadySync;

internal interface ISourceVolume
{
    ResolvedSource? Resolve(string fileReference);
    FileStream OpenRead(string path);
    long? GetFileUsn(SafeFileHandle handle);
}
