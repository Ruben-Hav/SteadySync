using System;
using System.IO;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace SteadySync.State;

public class SyncState
{
    [JsonPropertyName("cursor")]
    public string? Cursor { get; set; }
    
    [JsonPropertyName("updated_at")]
    public DateTime UpdatedAt { get; set; }
}

public class StateManager
{
    private readonly string _statePath;

    public StateManager(string statePath)
    {
        _statePath = statePath;
    }

    public SyncState? Load()
    {
        if (!File.Exists(_statePath)) return null;

        try
        {
            var json = File.ReadAllText(_statePath);
            return JsonSerializer.Deserialize<SyncState>(json, new JsonSerializerOptions
            {
                PropertyNameCaseInsensitive = true
            });
        }
        catch
        {
            return null; // Corrupted state, start fresh
        }
    }

    public void Save(string path)
    {
        var state = new SyncState
        {
            Cursor = path,
            UpdatedAt = DateTime.UtcNow
        };

        var json = JsonSerializer.Serialize(state, new JsonSerializerOptions { WriteIndented = true });
        var tmp = _statePath + ".tmp";
        
        File.WriteAllText(tmp, json);
        File.Move(tmp, _statePath, overwrite: true);
    }
}
