# justOnMac

Sets up the Steam version of Just Cause 3 to run on Apple Silicon Macs with
macOS 26 or later. Then just press **Play** in Steam.

**New in v0.4.2:** frames reach the screen much sooner. The game is still held
to your display's refresh rate without tearing, but finished frames no longer
wait in a long queue. The cost is that a few more frames repeat. In the game's
opening on our M5 Pro with a 120 Hz display, the only refresh rate we measured:

| | v0.4.1 | v0.4.2 |
|---|---|---|
| Time for a frame to reach the screen, typical | 32.8 ms | **7.1 ms** |
| Repeated frames, per minute | **0.2** | 2.6 |
| 1% low FPS, on the screen | **118.3** | 114.8 |
| 0.1% low FPS, on the screen | **105.1** | 83.0 |
| Average FPS | 120.0 | 119.9 |

To turn the limit off, add `BRIDGEPLAY_FPS_LIMIT_OFF=1 %command%` to the game's
launch options in Steam. The screen may then tear a little. To go back to
v0.4.1's limit, open the game's **Properties > Compatibility** in Steam, so that
Steam saves any pick you made in Bridgeplay's in-game sidebar. Then replace any
frame limit in the launch options with
`BRIDGEPLAY_FPS_LIMIT=display BRIDGEPLAY_FPS_LIMIT_OFF=0 %command%`. The
[release notes](https://github.com/JosiahHands/justOnMac/releases/latest) say
how this was measured.

## Install

To update or repair, skip to step 2.

### 1. Install the game in Steam

Steam for Mac only lets you download Just Cause 3 while it's set to act like
it's on Windows:

1. Install [Steam](https://store.steampowered.com/about/), open it, sign in,
   then quit it with **Steam > Quit Steam**.
2. In Terminal, run:

   ```bash
   echo "@sSteamCmdForcePlatformType windows" >> "$HOME/Library/Application Support/Steam/Steam.AppBundle/Steam/Contents/MacOS/steam_dev.cfg"
   ```

3. Open Steam, install Just Cause 3 and wait for the download to finish. Don't
   press **Play** yet. Then quit Steam.

### 2. Install justOnMac

Finish any Steam downloads, quit your games and read the [risks](#risks). Then
choose one:

**Click:** [download justOnMac](https://github.com/JosiahHands/justOnMac/releases/latest/download/justOnMac.zip),
unzip it if needed, and open it. If macOS blocks it and you trust it, click
**Open Anyway** in **System Settings > Privacy & Security**.

**Terminal:**

```bash
/bin/bash -c "$(curl -fsSL https://github.com/JosiahHands/justOnMac/releases/latest/download/install.sh)"
```

Both ask before changing anything. They turn off the Windows setting from step
1, because Bridgeplay needs Steam to know it's on a Mac. If the settings page
opens, turn on **Bridgeplay** under **App Management**. If a Steam update breaks
the game, quit Steam and use either option again. Keep the `~/justOnMac`
folder, because the game needs it.

For the best speed, plug in your Mac and turn off Low Power Mode.

## Risks

- [Bridgeplay](https://github.com/raymondchins/Bridgeplay#what-bridgeplay-changes-in-steam)
  modifies and re-signs Steam, which removes a macOS security protection
  (hardened runtime). Valve doesn't support this, and it may break the Steam
  Subscriber Agreement.
- justOnMac adds a launcher that skips Bridgeplay's setup steps when nothing it
  checks has changed. It doesn't check everything that Bridgeplay repairs. If
  something seems broken, add `BRIDGEPLAY_FULL_LAUNCH=1 %command%` to the launch
  options once, to run every step. The game can still get stuck before its first
  frame. If that happens, press **Stop** in Steam and try again.
- It's [unclear](https://github.com/raymondchins/Bridgeplay/blob/v0.7.74/docs/GPTK-LICENSE.md)
  whether Apple's Game Porting Toolkit license covers playing games.
- Setup has worked on one Mac with v0.1.0. The app's window hasn't been used for
  a full setup yet.

## Supported Macs

| Mac | Can it run the game? |
|---|---|
| Apple Silicon, macOS 26 or later | Yes |
| Apple Silicon, macOS 12–15 | After a [free macOS update](https://support.apple.com/122867) |
| Intel | [No, Bridgeplay doesn't support it](https://github.com/raymondchins/Bridgeplay/issues/1852) |

### Other options

justOnMac doesn't set these up, and we haven't tested them:

- **[Boot Camp](https://support.apple.com/102622)** (many Intel Macs): runs the
  game in Windows 10, which no longer gets regular updates. Back up your Mac
  first.
- **[GeForce NOW](https://www.nvidia.com/geforce-now/):** streams your Steam
  copy. Availability varies by region, and the free plan limits session length.
- **[CrossOver](https://www.codeweavers.com/crossover)** (paid, with a free
  trial): we found no reports of this game working on Intel or macOS 15 or
  earlier.

## Files and backups

Downloads, logs and backups are in `~/justOnMac/program` (or `program/` if you
built it yourself). Bridgeplay also uses
`~/Library/Application Support/bridgeplay` and a few other fixed places.

If Steam is set to act like it's on Windows, setup backs up the game and
`steam_dev.cfg` to `program/backups`, then removes that setting. You can delete
the `game-<build>` backup once the game works, but keep `steam_dev.cfg` for
[undoing setup](#undo-it).

**Game on another drive:** if the backup fails, install with Terminal, move
`~/justOnMac` to the game's drive, and run the `justOnMac` program inside it.
Always use that copy from then on.

## Undo it

1. If the game still starts, open its **Properties > Compatibility** in Steam
   and turn off its compatibility tool. Then quit Steam and delete
   `justonmac-proton` from `~/Library/Application Support/Steam/compatibilitytools.d`.
   If Steam isn't working, only delete that folder. To turn VSync back on,
   use the game's options.
2. Open `Bridgeplay.app` in `program/libs` and choose **Remove
   Everything**.
3. **Before opening Steam**, copy `program/backups/steam_dev.cfg`, if it exists,
   to `~/Library/Application Support/Steam/Steam.AppBundle/Steam/Contents/MacOS/`.
   Otherwise, Steam may delete the game.
4. If Steam's signature wasn't restored, reinstall the Steam app. Don't delete
   `~/Library/Application Support/Steam`, because it may contain the game.

## Development

You need an Apple Silicon Mac with Xcode or its Command Line Tools.

```sh
tools/setup.sh      # install Rust in tools/rust
tools/check.sh      # run checks and tests (--ignored runs the download tests)
tools/build.sh      # build the program and app in run/
tools/licenses.sh   # run after changing LICENSE, Rust or a library
tools/load-times.py # measure how long the game takes to start and close
tools/fps.py        # measure the game's 1% low FPS (--help explains both)
```

Merging program changes into `main` tests and publishes the next version. To
choose the version, change it in `program/Cargo.toml` and `program/Cargo.lock`,
or push a `vX.X.X` tag.

## License

[MIT](LICENSE). Notices for included code are in
[licenses.html](program/licenses.html) and shown by `justOnMac --licenses`.
Bridgeplay, Wine, Apple's software, Steam and the game have their own licenses
and aren't included.

This unofficial project isn't affiliated with the owners of any software named
here.
