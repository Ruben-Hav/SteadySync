# Installs SteadySync, backs up a small drive to a network folder, updates it, and uninstalls it.
# This changes the computer it runs on, so it is meant for CI.
$ErrorActionPreference = 'Stop'
if (-not $env:CI) { throw 'Only run this in CI.' }
$setup = Resolve-Path "$PSScriptRoot\..\dist\SteadySync-Setup.exe"
$program = "$env:ProgramFiles\SteadySync\SteadySync.exe"
$data = "$env:APPDATA\SteadySync"
$backup = '\\localhost\Backups\MyPC\X'

Add-Type -AssemblyName System.Windows.Forms, System.Drawing, Microsoft.VisualBasic
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class Wizard {
    delegate bool Each(IntPtr window, IntPtr data);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr FindWindowW(string type, string name);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr window, System.Text.StringBuilder text, int size);
    [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr window, Each each, IntPtr data);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr window, uint message, IntPtr a, IntPtr b);
    public static bool Press(string button) {
        bool found = false;
        EnumChildWindows(FindWindowW("TWizardForm", null), (window, data) => {
            var text = new System.Text.StringBuilder(100);
            GetWindowTextW(window, text, 100);
            if (text.ToString().Replace("&", "") != button || !IsWindowVisible(window)) return true;
            found = PostMessageW(window, 0xf5, IntPtr.Zero, IntPtr.Zero);
            return false;
        }, IntPtr.Zero);
        return found;
    }
}
public static class Settings {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr FindWindowW(string type, string name);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr SendMessageW(IntPtr window, uint message, IntPtr a, string text);
    [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr window, uint message, IntPtr a, IntPtr b);
    [DllImport("user32.dll")] static extern IntPtr GetDlgItem(IntPtr window, int id);
    [DllImport("user32.dll")] static extern bool IsWindowEnabled(IntPtr window);
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
    static IntPtr Window { get { return FindWindowW("SteadySyncSettings", null); } }
    public static bool Open { get { return Window != IntPtr.Zero; } }
    public static bool InFront { get { return Open && GetForegroundWindow() == Window; } }
    public static bool CanType { get { return IsWindowEnabled(GetDlgItem(Window, 17)); } }
    public static void Click(int button) { PostMessageW(Window, 0x111, (IntPtr)button, GetDlgItem(Window, button)); }
    public static void Type(int field, string text) { SendMessageW(GetDlgItem(Window, field), 0xc, IntPtr.Zero, text); }
}
'@
$save = 1; $add = 15; $from = 17; $to = 19

function Save-Picture([string]$name) {
    $area = [Windows.Forms.SystemInformation]::VirtualScreen
    $picture = New-Object Drawing.Bitmap $area.Width, $area.Height
    [Drawing.Graphics]::FromImage($picture).CopyFromScreen($area.Location, [Drawing.Point]::Empty, $area.Size)
    $picture.Save("$PSScriptRoot\..\dist\$name.png")
}
function Check([string]$what, [scriptblock]$test, [int]$seconds = 60) {
    $end = (Get-Date).AddSeconds($seconds)
    do {
        try { if (& $test) { return "ok: $what" } } catch { }
        Start-Sleep -Milliseconds 250
    } while ((Get-Date) -lt $end)
    Save-Picture 'failed'
    Get-Content "$data\config.toml", "$data\sync.log" -Tail 40 -ErrorAction SilentlyContinue | Out-Host
    Get-Process SteadySync* | Format-Table Id, Path, MainWindowTitle | Out-Host
    Get-ScheduledTask SteadySync -ErrorAction SilentlyContinue | Get-ScheduledTaskInfo | Out-Host
    throw "failed: $what"
}
function Text([string]$file) { Get-Content -LiteralPath "$backup\$file" -ErrorAction Stop }
# The engine, not only the settings.
function Engine { Get-CimInstance Win32_Process -Filter "Name='SteadySync.exe'" | Where-Object { $_.CommandLine -notmatch '--settings' } }

# A small NTFS drive, and a network folder.
@"
create vdisk file="$env:RUNNER_TEMP\test.vhdx" maximum=400 type=expandable
select vdisk file="$env:RUNNER_TEMP\test.vhdx"
attach vdisk
create partition primary
format fs=ntfs quick label=Test
assign letter=X
"@ | Set-Content "$env:RUNNER_TEMP\disk.txt" -Encoding ASCII
diskpart /s "$env:RUNNER_TEMP\disk.txt" | Out-Null
New-Item "$env:RUNNER_TEMP\share", X:\Documents, X:\NearDiskCache -ItemType Directory | Out-Null
New-SmbShare Backups "$env:RUNNER_TEMP\share" -FullAccess "$env:USERDOMAIN\$env:USERNAME" | Out-Null
'first' | Set-Content X:\Documents\letter.txt
'cache' | Set-Content X:\NearDiskCache\cache.txt

# Install it the way a person does: open the file, fill in the settings, and save.
if ([Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes("$PSScriptRoot\..\rust\target\release\steadysync-background.exe")) -match '(?i)vcruntime\d+\.dll') {
    throw 'failed: the program needs a library that not every PC has'
}
'ok: the program needs no other files'
$run = Start-Process $setup -PassThru
Check 'the setup has an Install button' { [Wizard]::Press('Install') }
Check 'the settings open during installing' { [Settings]::Open }
Start-Sleep 2
Save-Picture 'installing'
"in front: $([Settings]::InFront)"
[Settings]::Click($add)
Check 'a drive can be added' { [Settings]::CanType } 10
[Settings]::Type($from, 'X:\')
[Settings]::Type($to, $backup)
Save-Picture 'settings'
[Settings]::Click($save)
Check 'the installer finishes by itself' { $run.HasExited -and $run.ExitCode -eq 0 }
Check 'the backup starts' { Engine }
$task = Get-ScheduledTask SteadySync
Check 'it starts when you sign in, with the right settings' {
    $task.Actions[0].Execute -eq $program -and $task.Principal.RunLevel -eq 'Highest' -and
    $task.Settings.ExecutionTimeLimit -eq 'PT0S' -and -not $task.Settings.StopIfGoingOnBatteries -and
    $task.Triggers[0].CimClass.CimClassName -eq 'MSFT_TaskLogonTrigger'
} 1
Check 'a file is backed up' { (Text 'Documents\letter.txt') -eq 'first' }
'second' | Set-Content X:\Documents\letter.txt
Check 'a change is backed up' { (Text 'Documents\letter.txt') -eq 'second' }
Rename-Item X:\Documents\letter.txt note.txt
Check 'a renamed file is backed up, and the old one stays' { (Text 'Documents\note.txt') -eq 'second' -and (Text 'Documents\letter.txt') }
New-Item X:\Documents\Project\Photos, X:\Archive -ItemType Directory | Out-Null
'plan' | Set-Content X:\Documents\Project\plan.txt
1..30 | ForEach-Object { "photo $_" | Set-Content "X:\Documents\Project\Photos\$_.txt" }
Check 'a folder is backed up' {
    (Text 'Documents\Project\plan.txt') -eq 'plan' -and -not (1..30 | Where-Object { (Text "Documents\Project\Photos\$_.txt") -ne "photo $_" })
}
[IO.Directory]::Move('X:\Documents\Project', 'X:\Archive\Old')
Check 'everything in a moved folder is backed up, and the old copy stays' {
    (Text 'Archive\Old\plan.txt') -eq 'plan' -and (Text 'Documents\Project\plan.txt') -eq 'plan' -and
    -not (1..30 | Where-Object { (Text "Archive\Old\Photos\$_.txt") -ne "photo $_" })
}
[Microsoft.VisualBasic.FileIO.FileSystem]::DeleteDirectory('X:\Archive\Old', 'OnlyErrorDialogs', 'SendToRecycleBin')
'later' | Set-Content X:\Documents\later.txt
Check 'the backup goes on after deleting a folder' { (Text 'Documents\later.txt') -eq 'later' }
Start-Sleep 5
Check 'a deleted folder stays in the backup, without the Recycle Bin' {
    (Get-ChildItem 'X:\$RECYCLE.BIN' -Recurse -Force -Filter plan.txt) -and (Text 'Archive\Old\plan.txt') -eq 'plan' -and
    -not (Test-Path -LiteralPath ($backup + '\$RECYCLE.BIN'))
} 1
Check 'the cache of NearDisk is skipped' { -not (Test-Path "$backup\NearDiskCache\cache.txt") } 1

# Update it while it runs.
$old = (Engine).ProcessId
$settings = Get-FileHash "$data\config.toml"
$run = Start-Process $setup '/VERYSILENT' -PassThru
Check 'it can be updated without questions' { $run.HasExited -and $run.ExitCode -eq 0 }
Check 'the backup goes on after that' { (Engine) -and (Engine).ProcessId -ne $old }
'third' | Set-Content X:\Documents\note.txt
Check 'with the same settings' { (Text 'Documents\note.txt') -eq 'third' -and (Get-FileHash "$data\config.toml").Hash -eq $settings.Hash }

# The Start menu.
$shortcut = (New-Object -ComObject WScript.Shell).CreateShortcut("$env:ProgramData\Microsoft\Windows\Start Menu\Programs\SteadySync settings.lnk")
Stop-ScheduledTask SteadySync
Check 'it can be stopped' { -not (Engine) }
# Like after a version before 2.5.2: a file is missing, and only a new full scan can find that.
Remove-Item "$backup\Documents\later.txt"
python -c "import sqlite3; sqlite3.connect('C:/ProgramData/SteadySync/state-final.db').execute('PRAGMA user_version=0')"
if ($LASTEXITCODE) { throw 'failed: change the version of the state database' }
Start-Process $shortcut.TargetPath $shortcut.Arguments
Check 'the settings open from the Start menu' { [Settings]::Open }
[Settings]::Type(10, '4')
[Settings]::Click($save)
Check 'saving starts a backup that was not running' { (Engine) -and (Get-Content "$data\config.toml" -Raw) -match 'copy_workers = 4' }
'fourth' | Set-Content X:\Documents\note.txt
Check 'and it works' { (Text 'Documents\note.txt') -eq 'fourth' }
Check 'after an update from an older version, missing files are backed up' { (Text 'Documents\later.txt') -eq 'later' }

$entry = Get-ItemProperty 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*' | Where-Object DisplayName -like 'SteadySync*'
"installed as: $($entry.DisplayName) $($entry.DisplayVersion)"
Start-Process $entry.UninstallString.Trim('"') '/VERYSILENT' -Wait
Check 'uninstalling removes the program' {
    -not (Get-Process SteadySync -ErrorAction SilentlyContinue) -and -not (Test-Path (Split-Path $program)) -and
    -not (Get-ScheduledTask SteadySync -ErrorAction SilentlyContinue) -and -not (Test-Path $shortcut.FullName)
}
Check 'the backup and the settings stay' { (Text 'Documents\note.txt') -eq 'fourth' -and (Test-Path "$data\config.toml") } 1
