<img src="assets/steadysync.png" width="80" align="right" alt="">

# SteadySync

Quiet, continuous backup of whole Windows drives to a NAS or network folder.

SteadySync copies a drive once, then follows what Windows records about changed files, so it never has to search the whole drive again. It slows down when your network gets busy, and picks up where it left off after a restart. Your backup is just normal files and folders that you can open anywhere.

<img src="assets/settings.png" width="380" alt="The SteadySync settings">
<img src="assets/panel.png" width="420" alt="The panel of the icon next to the clock">

## Install

You need 64-bit Windows 10 (1809) or 11, an administrator account, and a network folder you can write to. The drives you back up must be NTFS, which is normal for Windows.

1. Run `SteadySync-Setup.exe` from [Releases](https://github.com/Ruben-Hav/SteadySync/releases) and click **Install**. If Windows says it doesn't know the program, click **More info > Run anyway**.
2. In the settings that open, click **Add**, choose a drive and a network folder, such as `C:\` and `\\nas\Backups\MyPC\C`, and click **Save**.

The backup starts right away, and from then on every time you sign in. If your NAS asks for a password, open the network folder in Explorer once and let Windows remember it.

To update, run the new setup file. To uninstall, use **Settings > Apps** in Windows. Your settings and backup stay in both cases.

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
- `installer/build.ps1` makes the setup file. It needs Rust, the Visual Studio C++ build tools, Python and [Inno Setup 6](https://jrsoftware.org/isinfo.php).
- [`src/SteadySync/`](src/SteadySync/README.md): the original C# version, kept as a reference.
- [`benchmarks/`](benchmarks/README.md): benchmarks of the C# version.

To release, update the version in `rust/Cargo.toml` and push a `v*` tag. GitHub then makes a draft release.

## License

[GPL-3.0](LICENSE)
