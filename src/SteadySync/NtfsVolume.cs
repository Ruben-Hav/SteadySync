using Microsoft.Win32.SafeHandles;
using System.Buffers.Binary;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

namespace SteadySync;

internal sealed class NtfsVolume : IDisposable, ISourceVolume
{
    private const int BufferSize = 256 * 1024;
    private readonly SafeFileHandle _volumeHandle;
    private readonly SafeFileHandle _rootHandle;
    private readonly byte[] _scratch = new byte[BufferSize];
    private SelfFileExclusions? _selfExclusions;

    internal void ExcludeSelfFiles(string statePath, string logPath) =>
        _selfExclusions = new SelfFileExclusions(Root, [statePath, statePath + "-wal", statePath + "-shm", statePath + "-journal", logPath]);

    internal void ClearSelfExclusions() => _selfExclusions?.Clear();
    private readonly byte[] _journalInfo = new byte[80];

    public string Root { get; }
    public string SerialNumber { get; }
    public string FileSystem { get; }

    public NtfsVolume(string configuredRoot)
    {
        Root = Path.GetPathRoot(Path.GetFullPath(configuredRoot))
            ?? throw new InvalidOperationException($"Cannot determine volume root for {configuredRoot}.");

        var volumeName = new StringBuilder(261);
        var fileSystemName = new StringBuilder(261);
        if (!WindowsNative.GetVolumeInformationW(Root, volumeName, volumeName.Capacity, out var serial, out _, out _, fileSystemName, fileSystemName.Capacity))
        {
            throw WindowsNative.LastError($"Unable to query volume information for {Root}");
        }

        SerialNumber = serial.ToString("X8");
        FileSystem = fileSystemName.ToString();
        if (!FileSystem.Equals("NTFS", StringComparison.OrdinalIgnoreCase))
        {
            throw new NotSupportedException($"{Root} uses {FileSystem}. This build currently requires NTFS for restart-safe journal tracking.");
        }

        var devicePath = $@"\\.\{Root[..2]}";
        _volumeHandle = WindowsNative.CreateFileW(
            devicePath,
            WindowsNative.GenericRead | WindowsNative.GenericWrite,
            WindowsNative.ShareRead | WindowsNative.ShareWrite | WindowsNative.ShareDelete,
            IntPtr.Zero,
            WindowsNative.OpenExisting,
            0,
            IntPtr.Zero);
        if (_volumeHandle.IsInvalid)
        {
            throw WindowsNative.LastError($"Unable to open {devicePath}. Run SteadySync as administrator");
        }

        _rootHandle = WindowsNative.CreateFileW(
            Root,
            WindowsNative.GenericRead,
            WindowsNative.ShareRead | WindowsNative.ShareWrite | WindowsNative.ShareDelete,
            IntPtr.Zero,
            WindowsNative.OpenExisting,
            WindowsNative.FileFlagBackupSemantics,
            IntPtr.Zero);
        if (_rootHandle.IsInvalid)
        {
            var exception = WindowsNative.LastError($"Unable to open the root directory for {Root}");
            _volumeHandle.Dispose();
            throw exception;
        }
    }

    public JournalInfo EnsureAndQueryJournal()
    {
        try
        {
            return QueryJournal();
        }
        catch (Win32Exception exception) when (exception.NativeErrorCode == WindowsNative.ErrorJournalNotActive)
        {
            var create = new WindowsNative.CreateUsnJournalData
            {
                MaximumSize = 64UL * 1024 * 1024,
                AllocationDelta = 8UL * 1024 * 1024
            };
            if (!WindowsNative.DeviceIoControl(
                    _volumeHandle, WindowsNative.FsctlCreateUsnJournal,
                    ref create, Marshal.SizeOf<WindowsNative.CreateUsnJournalData>(),
                    IntPtr.Zero, 0, out _, IntPtr.Zero))
            {
                throw WindowsNative.LastError($"Unable to create the USN journal on {Root}");
            }
            return QueryJournal();
        }
    }

    public JournalInfo QueryJournal()
    {
        var output = _journalInfo;
        if (!WindowsNative.DeviceIoControl(
                _volumeHandle, WindowsNative.FsctlQueryUsnJournal,
                IntPtr.Zero, 0, output, output.Length, out var returned, IntPtr.Zero))
        {
            throw WindowsNative.LastError($"Unable to query the USN journal on {Root}");
        }
        if (returned < 56)
        {
            throw new InvalidDataException($"USN journal data for {Root} was unexpectedly short ({returned} bytes).");
        }

        return new JournalInfo(
            BinaryPrimitives.ReadUInt64LittleEndian(output.AsSpan(0, 8)),
            BinaryPrimitives.ReadInt64LittleEndian(output.AsSpan(8, 8)),
            BinaryPrimitives.ReadInt64LittleEndian(output.AsSpan(16, 8)),
            BinaryPrimitives.ReadInt64LittleEndian(output.AsSpan(24, 8)),
            BinaryPrimitives.ReadUInt64LittleEndian(output.AsSpan(40, 8)));
    }

    public MftBatch EnumerateMft(ulong cursor)
    {
        var input = new WindowsNative.MftEnumData
        {
            StartFileReferenceNumber = unchecked((long)cursor),
            LowUsn = 0,
            HighUsn = long.MaxValue
        };
        var output = _scratch;
        if (!WindowsNative.DeviceIoControl(
                _volumeHandle, WindowsNative.FsctlEnumUsnData,
                ref input, Marshal.SizeOf<WindowsNative.MftEnumData>(),
                output, output.Length, out var returned, IntPtr.Zero))
        {
            var error = Marshal.GetLastWin32Error();
            if (error == WindowsNative.ErrorHandleEof)
            {
                return new MftBatch(cursor, [], true);
            }
            throw new Win32Exception(error, $"Unable to enumerate the MFT on {Root}");
        }

        if (returned < 8)
        {
            return new MftBatch(cursor, [], true);
        }

        var nextCursor = BinaryPrimitives.ReadUInt64LittleEndian(output.AsSpan(0, 8));
        var entries = ParseRecords(output, 8, returned, (fileReference, usn, attributes, reason) =>
        {
            var kind = (attributes & WindowsNative.FileAttributeDirectory) != 0 ? JobKind.Directory : JobKind.File;
            return new DiscoveredEntry(
                $"F:{fileReference}", fileReference, usn, kind, null, (int)JobPriority.Baseline);
        });
        return new MftBatch(nextCursor, entries, false);
    }

    public JournalBatch ReadJournal(long startUsn, ulong expectedJournalId)
    {
        var input = new WindowsNative.ReadUsnJournalData
        {
            StartUsn = startUsn,
            ReasonMask = uint.MaxValue,
            ReturnOnlyOnClose = 1,
            Timeout = 0,
            BytesToWaitFor = 0,
            UsnJournalId = expectedJournalId
        };
        var output = _scratch;
        if (!WindowsNative.DeviceIoControl(
                _volumeHandle, WindowsNative.FsctlReadUsnJournal,
                ref input, Marshal.SizeOf<WindowsNative.ReadUsnJournalData>(),
                output, output.Length, out var returned, IntPtr.Zero))
        {
            throw WindowsNative.LastError($"Unable to read the USN journal on {Root}");
        }
        if (returned < 8)
        {
            return new JournalBatch(startUsn, [], false);
        }

        var nextUsn = BinaryPrimitives.ReadInt64LittleEndian(output.AsSpan(0, 8));
        var entries = ParseRecords(output, 8, returned, (fileReference, usn, attributes, reason) =>
        {
            if (_selfExclusions?.Contains(fileReference, reason) == true) return null;
            var kind = (attributes & WindowsNative.FileAttributeDirectory) != 0 ? JobKind.Directory : JobKind.File;
            return new DiscoveredEntry(
                $"F:{fileReference}", fileReference, usn, kind, null, (int)JobPriority.Journal, reason);
        });
        return new JournalBatch(nextUsn, entries, entries.Count != 0);
    }

    public ResolvedSource? Resolve(string fileReference)
    {
        var isExtended = fileReference.Length == 33 && fileReference[0] == 'X';
        ulong fileId;
        ulong fileIdHigh;
        if (isExtended)
        {
            byte[] raw;
            try
            {
                raw = Convert.FromHexString(fileReference[1..]);
            }
            catch (FormatException)
            {
                throw new InvalidDataException($"Invalid NTFS file reference: {fileReference}");
            }
            fileId = BinaryPrimitives.ReadUInt64LittleEndian(raw.AsSpan(0, 8));
            fileIdHigh = BinaryPrimitives.ReadUInt64LittleEndian(raw.AsSpan(8, 8));
        }
        else if (!ulong.TryParse(fileReference, System.Globalization.NumberStyles.HexNumber, null, out fileId))
        {
            throw new InvalidDataException($"Invalid NTFS file reference: {fileReference}");
        }
        else
        {
            fileIdHigh = 0;
        }

        var descriptor = new WindowsNative.FileIdDescriptor
        {
            Size = (uint)Marshal.SizeOf<WindowsNative.FileIdDescriptor>(),
            Type = isExtended ? WindowsNative.FileIdType.ExtendedFileId : WindowsNative.FileIdType.FileId,
            FileId = unchecked((long)fileId),
            FileIdHigh = unchecked((long)fileIdHigh)
        };
        using var handle = WindowsNative.OpenFileById(
            _rootHandle,
            ref descriptor,
            0,
            WindowsNative.ShareRead | WindowsNative.ShareWrite | WindowsNative.ShareDelete,
            IntPtr.Zero,
            WindowsNative.FileFlagBackupSemantics);
        if (handle.IsInvalid)
        {
            var error = Marshal.GetLastWin32Error();
            if (error is 2 or 3 or WindowsNative.ErrorInvalidParameter or WindowsNative.ErrorNotFound)
            {
                return null;
            }
            throw new Win32Exception(error, $"Unable to resolve file reference {fileReference} on {Root} (Win32 error {error})");
        }

        var path = GetPath(handle);
        if (path is null) return null;
        if (WindowsNative.GetFileInformationByHandle(handle, out var metadata))
        {
            var nativeAttributes = (FileAttributes)metadata.Attributes;
            var nativeDirectory = (nativeAttributes & FileAttributes.Directory) != 0;
            var nativeLength = nativeDirectory ? 0 : checked((long)(((ulong)metadata.SizeHigh << 32) | metadata.SizeLow));
            var nativeModified = DateTime.FromFileTimeUtc(
                ((long)metadata.WriteTime.dwHighDateTime << 32) | (uint)metadata.WriteTime.dwLowDateTime).Ticks;
            return new ResolvedSource(path, nativeDirectory, nativeLength, nativeModified, nativeAttributes);
        }
        FileAttributes attributes;
        try
        {
            attributes = File.GetAttributes(path);
        }
        catch (FileNotFoundException)
        {
            return null;
        }
        catch (DirectoryNotFoundException)
        {
            return null;
        }

        var isDirectory = (attributes & FileAttributes.Directory) != 0;
        if (isDirectory)
        {
            return new ResolvedSource(path, true, 0, Directory.GetLastWriteTimeUtc(path).Ticks, attributes);
        }

        var info = new FileInfo(path);
        return info.Exists
            ? new ResolvedSource(path, false, info.Length, info.LastWriteTimeUtc.Ticks, attributes)
            : null;
    }

    public FileStream OpenRead(string path)
    {
        var handle = WindowsNative.CreateFileW(
            path,
            WindowsNative.GenericRead,
            WindowsNative.ShareRead | WindowsNative.ShareWrite | WindowsNative.ShareDelete,
            IntPtr.Zero,
            WindowsNative.OpenExisting,
            WindowsNative.FileFlagBackupSemantics | WindowsNative.FileFlagSequentialScan | WindowsNative.FileFlagOverlapped,
            IntPtr.Zero);
        if (handle.IsInvalid)
        {
            var error = Marshal.GetLastWin32Error();
            handle.Dispose();
            throw new Win32Exception(error, $"Unable to open source file {path}");
        }
        return new FileStream(handle, FileAccess.Read, 1, true);
    }

    public long? GetFileUsn(SafeFileHandle fileHandle) => ReadFileUsn(fileHandle);

    internal static long? ReadFileUsn(SafeFileHandle fileHandle)
    {
        // DeviceIoControl without OVERLAPPED needs a synchronous handle. Reopen
        // the same file object (not its possibly renamed pathname) for metadata.
        using var metadataHandle = WindowsNative.ReOpenFile(fileHandle, WindowsNative.FileReadAttributes,
            WindowsNative.ShareRead | WindowsNative.ShareWrite | WindowsNative.ShareDelete,
            WindowsNative.FileFlagBackupSemantics);
        if (metadataHandle.IsInvalid) return null;
        var output = new byte[128];
        if (!WindowsNative.DeviceIoControl(
                metadataHandle, WindowsNative.FsctlReadFileUsnData,
                IntPtr.Zero, 0, output, output.Length, out var returned, IntPtr.Zero) || returned < 32)
        {
            return null;
        }
        var major = BinaryPrimitives.ReadUInt16LittleEndian(output.AsSpan(4, 2));
        return major switch
        {
            2 => BinaryPrimitives.ReadInt64LittleEndian(output.AsSpan(24, 8)),
            3 when returned >= 48 => BinaryPrimitives.ReadInt64LittleEndian(output.AsSpan(40, 8)),
            _ => null
        };
    }

    private static List<DiscoveredEntry> ParseRecords(
        byte[] buffer,
        int start,
        int returned,
        Func<string, long, uint, uint, DiscoveredEntry?> factory)
    {
        var result = new List<DiscoveredEntry>();
        var offset = start;
        while (offset + 8 <= returned)
        {
            var recordLength = BinaryPrimitives.ReadInt32LittleEndian(buffer.AsSpan(offset, 4));
            if (recordLength <= 0 || offset + recordLength > returned) break;
            var major = BinaryPrimitives.ReadUInt16LittleEndian(buffer.AsSpan(offset + 4, 2));
            if (major == 2 && recordLength >= 60)
            {
                var fileId = BinaryPrimitives.ReadUInt64LittleEndian(buffer.AsSpan(offset + 8, 8));
                var usn = BinaryPrimitives.ReadInt64LittleEndian(buffer.AsSpan(offset + 24, 8));
                var reason = BinaryPrimitives.ReadUInt32LittleEndian(buffer.AsSpan(offset + 40, 4));
                var attributes = BinaryPrimitives.ReadUInt32LittleEndian(buffer.AsSpan(offset + 52, 4));
                var entry = factory(fileId.ToString("X16"), usn, attributes, reason);
                if (entry is not null) result.Add(entry);
            }
            else if (major == 3 && recordLength >= 76)
            {
                var fileReference = "X" + Convert.ToHexString(buffer.AsSpan(offset + 8, 16));
                var usn = BinaryPrimitives.ReadInt64LittleEndian(buffer.AsSpan(offset + 40, 8));
                var reason = BinaryPrimitives.ReadUInt32LittleEndian(buffer.AsSpan(offset + 56, 4));
                var attributes = BinaryPrimitives.ReadUInt32LittleEndian(buffer.AsSpan(offset + 68, 4));
                var entry = factory(fileReference, usn, attributes, reason);
                if (entry is not null) result.Add(entry);
            }
            offset += recordLength;
        }
        return result;
    }

    internal static string? GetPath(SafeFileHandle handle)
    {
        var capacity = 1024;
        while (capacity <= 32768)
        {
            var builder = new StringBuilder(capacity);
            var length = WindowsNative.GetFinalPathNameByHandleW(handle, builder, (uint)builder.Capacity, 0);
            if (length == 0) return null;
            if (length < builder.Capacity)
            {
                var path = builder.ToString();
                if (path.StartsWith(@"\\?\UNC\", StringComparison.OrdinalIgnoreCase)) return @"\\" + path[8..];
                if (path.StartsWith(@"\\?\", StringComparison.OrdinalIgnoreCase)) return path[4..];
                return path;
            }
            capacity = checked((int)length + 1);
        }
        return null;
    }

    public void Dispose()
    {
        _rootHandle.Dispose();
        _volumeHandle.Dispose();
    }
}
