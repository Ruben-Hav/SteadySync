# SteadySync

Quiet, continuous backup of whole Windows drives to a NAS or network folder.

SteadySync copies a drive once, then follows what Windows records about changed files, so it never has to search the whole drive again. It slows down when your network gets busy, and picks up where it left off after a restart. Your backup is just normal files and folders that you can open anywhere.

<img src="assets/settings.png" width="380" alt="The SteadySync settings">
<img src="assets/panel.png" width="420" alt="The panel of the icon next to the clock">

## Install

You need 64-bit Windows 10 or 11, an administrator account, and a network folder you can write to. The drives you back up must be NTFS, which is normal for Windows.

There is no download yet, so you build the program first.

1. Install [Rust](https://rustup.rs) and the Visual Studio C++ build tools (a few GB):

   ```powershell
   winget install Rustlang.Rustup
   winget install Microsoft.VisualStudio.2022.BuildTools --override "--passive --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
   ```

2. Download this repository with **Code > Download ZIP** and extract it. Open PowerShell **as administrator** in that folder and build it:

   ```powershell
   powershell -ExecutionPolicy Bypass -File rust\build.ps1
   ```

3. In the same window, install it and have it start when you sign in:

   ```powershell
   $folder = "$env:ProgramFiles\SteadySync"
   Stop-ScheduledTask SteadySync -ErrorAction SilentlyContinue
   Wait-Process SteadySync -Timeout 60 -ErrorAction SilentlyContinue
   New-Item $folder -ItemType Directory -Force | Out-Null
   Copy-Item artifacts\releases\2.5.0-rust\SteadySync.exe $folder
   $task = @{
       TaskName = 'SteadySync'
       Action   = New-ScheduledTaskAction -Execute "$folder\SteadySync.exe"
       Trigger  = New-ScheduledTaskTrigger -AtLogOn -User "$env:USERDOMAIN\$env:USERNAME"
       Settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit 0 -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
       RunLevel = 'Highest'
   }
   Register-ScheduledTask @task -Force | Out-Null
   Start-ScheduledTask SteadySync
   ```

4. The settings open. Click **Add**, choose a drive and a network folder, such as `C:\` and `\\nas\Backups\MyPC\C`, and click **Save**.

If your NAS asks for a password, open the network folder in Explorer once and let Windows remember it.

**Update:** download the new version and repeat steps 2 and 3. Your settings and progress are kept.

**Uninstall:** run this in PowerShell as administrator. Your backup and settings stay.

```powershell
Stop-ScheduledTask SteadySync
Wait-Process SteadySync -Timeout 60 -ErrorAction SilentlyContinue
Unregister-ScheduledTask SteadySync -Confirm:$false
Remove-Item "$env:ProgramFiles\SteadySync" -Recurse
```

## Good to know

- The icon next to the clock shows how the backup is doing. Click it for details, and the gear for the settings. Windows can hide it behind the **^**; drag it out to always see it.
- It starts slowly and speeds up while the network stays quiet. The first copy of a full drive can take days, and you can restart your PC in the meantime.
- To restore something, copy it back from the network folder.
- Each file has one copy: the newest. Older versions are not kept, so a file you damage is damaged in the backup soon after.
- Nothing is ever deleted from the backup. Files you delete, rename or move stay there under their old name too.
- Files that a program keeps locked are skipped until they change again. Some lag is normal.
- It is not a disk image: you can't start Windows from it. Permissions, links and alternate data streams are not copied.
- Because permissions are not copied, anyone who can open the network folder can read everything in it. Give only yourself access.
- On the Windows drive, SteadySync enlarges the list that Windows keeps of changes to 512 MB, so that it can still catch up after falling behind.
- Settings and the log are in `%APPDATA%\SteadySync`, the progress in `C:\ProgramData\SteadySync`.
- With [NearDisk](https://github.com/Ruben-Hav/NearDisk) 0.6.0 or later, both share one icon, and its cache is skipped.
- SteadySync sends nothing to anyone but your NAS.

## Development

- [`rust/`](rust/README.md): the program, how it works, and all settings and commands.
- [`rust/VALIDATION.md`](rust/VALIDATION.md): what was tested and measured.
- [`src/SteadySync/`](src/SteadySync/README.md): the original C# version, kept as a reference.
- [`benchmarks/`](benchmarks/README.md): benchmarks of the C# version.
