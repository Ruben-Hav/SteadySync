namespace SteadySync;

internal sealed class Log : IDisposable
{
    private readonly object _gate = new();
    private readonly string _path;
    private StreamWriter? _writer;

    public Log(string path)
    {
        _path = path;
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        RotateIfNeeded();
        _writer = CreateWriter();
    }

    public void Info(string message) => Write("INFO", message);
    public void Warning(string message) => Write("WARN", message);
    public void Error(string message) => Write("ERROR", message);

    private void Write(string level, string message)
    {
        var line = $"{DateTime.Now:yyyy-MM-dd HH:mm:ss} [{level}] {message}";
        lock (_gate)
        {
            Console.WriteLine(line);
            _writer?.WriteLine(line);
            _writer?.Flush();
            if (_writer?.BaseStream.Length > 10 * 1024 * 1024)
            {
                _writer.Dispose();
                _writer = null;
                RotateIfNeeded();
                _writer = CreateWriter();
            }
        }
    }

    private StreamWriter CreateWriter() => new(new FileStream(_path, FileMode.Append, FileAccess.Write, FileShare.ReadWrite), leaveOpen: false)
    {
        AutoFlush = false
    };

    private void RotateIfNeeded()
    {
        if (!File.Exists(_path) || new FileInfo(_path).Length <= 10 * 1024 * 1024)
        {
            return;
        }

        var previous = _path + ".1";
        if (File.Exists(previous)) File.Delete(previous);
        File.Move(_path, previous);
    }

    public void Dispose()
    {
        lock (_gate)
        {
            _writer?.Dispose();
            _writer = null;
        }
    }
}
