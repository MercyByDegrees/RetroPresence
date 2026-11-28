# RetroPresence

RetroPresence mirrors your current [RetroAchievements](https://retroachievements.org/) game to Discord-compatible desktop clients, including Yapfast. It runs from a single Windows x64 executable with a native Settings window and system tray icon. Settings, polling and Discord RPC run in the same process.

## Try the Windows preview

1. Download `RetroPresence.exe` from [Releases](https://github.com/MercyByDegrees/RetroPresence/releases) and put it in a writable folder.
2. Open the EXE and enter your RetroAchievements username and Web API key, then select **Connect**. Get the key from your [RetroAchievements settings](https://retroachievements.org/settings).
3. Open Yapfast or desktop Discord. Start a RetroAchievements-enabled game and allow one polling interval for the update. The **Status** page reports whether the RPC client acknowledged your activity.
4. Close Settings to keep RetroPresence in the tray. Left-click the tray icon to reopen Settings. Use **Exit App** or **Exit RetroPresence** to clear the activity and quit.

The EXE writes `portable-data/config.json` and a local log beside itself. The key is encrypted with Windows DPAPI for the current Windows user. If you have a compatible Windows portable CheevoPresence configuration, you can copy its `portable-data/config.json` to this app's folder while using the same Windows account on the same PC. You can also enter your account details fresh. Share logs only after checking them for account details and never share your config.

- The default polling interval is 15 seconds. If you're upgrading, open **Behavior** and set **Poll every (seconds)** to 15 to update a previously saved interval. The supported range is 15–120 seconds.
- `RetroPresence.exe --tray` starts minimized to the tray. `RetroPresence.exe --exit` asks the running instance to exit.
- The app tries `discord-ipc-0` through `discord-ipc-9` and verifies RPC replies. Yapfast builds that honor RPC activity names can show the game title on both the compact status and expanded card. Card headings can differ in official Discord.
- The preview defaults to the upstream public Discord application ID for compatibility. You can set `discord_application_id` in `portable-data/config.json` while RetroPresence is closed if you have your own registered Discord application ID.
- The Rust preview targets Windows x64. Upstream role badges, native autostart integration, automatic updating and macOS/Linux builds are outside this preview.

## Faster local activity

In RetroPresence, open **Emulators**, enable **Use local emulator activity**, and select **Save settings**. Keep your RetroAchievements account connected for achievement counts, artwork and playtime.

- **DuckStation** — In **Settings → Advanced**, enable **Log To File** and set **Log Level** to **Developer** so game unloads are also logged. RetroPresence looks for `duckstation.log` in the emulator's user directory or beside its executable.
- **PCSX2** — Keep file logging enabled. It is on by default in current builds. RetroPresence looks for `emulog.txt` under the PCSX2 `logs` folder, such as `Documents\PCSX2\logs`, or beside the executable.
- If the log is in a custom location, paste the full path to the log file or its folder into the corresponding **Emulators** field and save. If you enabled logging during a game, stop the game and boot it again once so the log records its title and game ID.

RetroPresence checks the logs once per second and groups rapid changes before sending them to Discord or Yapfast. **Status** shows the source of the current activity, and **Emulators** shows whether the log is readable and contains a game-start entry. This preview reads the built-in RetroAchievements integration's log entries. If it cannot identify a local game, it uses RetroAchievements activity. Achievement progress follows the RetroAchievements polling interval.

## Updates

RetroPresence checks GitHub for a newer stable release when it starts. It stays silent if there is nothing to install. To check manually, open **About → Check for Updates**. RetroPresence asks before downloading or installing a new version.

The updater verifies the Windows EXE against the GitHub release asset's SHA-256 digest, then restarts the app from the same folder. If the new EXE cannot start, it restores the previous one. Settings in `portable-data` stay in place. Prereleases are available for manual download on GitHub.

## Build and test

Install [Rust](https://rustup.rs/) for `x86_64-pc-windows-msvc` and the Visual Studio C++ build tools with a Windows SDK. Run these commands from an **x64 Native Tools Command Prompt** at the repository root.

```text
cargo test --locked
cargo build --locked --release
```

The executable is at `target/release/RetroPresence.exe`. The tests cover Windows DPAPI, RetroAchievements response parsing, activity fields and a local named-pipe RPC exchange. To smoke-test the distributable, copy just the EXE to an empty writable directory. Open Settings, close to the tray, and reopen it. Check Task Manager to confirm a single running instance in each state.

The Windows workflow tests and builds the EXE. Release maintainers can attach a tested release build to a tag with `gh release create <tag> target/release/RetroPresence.exe --prerelease --generate-notes`.

## License

RetroPresence is a GPL-3.0 fork of [CheevoPresence](https://github.com/denzi-gh/CheevoPresence) by Denzi and contributors. The history and console artwork mappings come from that project. See [LICENSE](LICENSE) for the terms.
