## justOnMac v0.4.2: frames reach the screen sooner

To update, run justOnMac again with either install option. It downloads the updates, then closes Steam to install them.

| High graphics, the game's opening, one M5 Pro with a 120 Hz display | v0.4.1 (11 runs) | v0.4.2 (3 runs) |
|---|---|---|
| Time for a frame to reach the screen, typical | 32.8 ms | **7.1 ms** |
| Repeated frames, per minute | **0.2** | 2.6 |
| 1% low FPS, on the screen | **118.3** | 114.8 |
| 0.1% low FPS, on the screen | **105.1** | 83.0 |
| Average FPS | 120.0 | 119.9 |
| CPU use | 2.67 cores | 2.68 cores |
| CPU power | 7.1 W | 7.2 W |
| Memory | 6.2 GB | 6.3 GB |

- **Frame pacing:** v0.4.1 held the game to the display's refresh rate with Bridgeplay's frame limit. That turns VSync on, which stops tearing, but it also lets finished frames wait in a queue. justOnMac now paces the game itself. It keeps VSync on, learns when the display refreshes and how long the game's frames need, and times each frame for the refresh it's meant for.
- **The tradeoff:** v0.4.1's queue also hid frames that ran late. With almost no queue, a late frame is more likely to show, as a repeat of the frame before it. After one, justOnMac starts frames about two refreshes ahead at 120 Hz, for about 3 seconds, to hide the next one. Even so, v0.4.2 shows frames slightly less evenly than v0.4.1, in return for much less delay. We only measured this at 120 Hz.
- **Going back to v0.4.1's limit:** open the game's **Properties > Compatibility** in Steam, so that Steam saves any pick you made in Bridgeplay's in-game sidebar. Until then, that pick wins over the launch options. Then replace any frame limit in the launch options with `BRIDGEPLAY_FPS_LIMIT=display BRIDGEPLAY_FPS_LIMIT_OFF=0 %command%`. The second setting matters if you've ever turned the limit off, because Bridgeplay may have saved that.
- **Your choices are kept:** a frame limit you chose in Steam's launch options, in Bridgeplay's in-game sidebar or in its game files is used instead of the pacer. One you turn on in the sidebar while playing takes over straight away. Frame generation and Bridgeplay's sustained performance mode (`SUSTAINED=1`) keep Bridgeplay's own limit. Bridgeplay's VSync setting (`VSYNC=1`) doesn't, because the pacer has VSync on anyway. To turn the limit off, add `BRIDGEPLAY_FPS_LIMIT_OFF=1 %command%` to the game's launch options in Steam. The screen may then tear a little.
- **Bridgeplay's settings files:** justOnMac now follows Bridgeplay's own rules for which files count, so a file that Bridgeplay ignores, such as one that's too large, no longer affects the frame limit.
- **Safer fast starts:** the launcher starts the game quickly by repeating the last start that Bridgeplay prepared. It's now stricter about when that's safe. Bridgeplay starts the game instead if its own files or settings, its version of Wine, the links in the game's app, drive S: or the main files it adds to the game's Wine folder have changed. This doesn't cover everything that Bridgeplay repairs: it leaves out Wine's links to fonts and some graphics files, mostly ones for 32-bit programs. To run every step, add `BRIDGEPLAY_FULL_LAUNCH=1 %command%` to the launch options for one start.
- **After a crash:** if a fast start ends in a crash, Bridgeplay now does all of its steps at the next start. justOnMac finds crashes from the exit code and from the messages in Wine's log that Bridgeplay looks for. If the game ran for a minute or more and its crash left no such message, it can look the same as quitting, and the next start is still a fast one.
- **Lower CPU use, if you want it:** the game has a hidden `-j` option for how many job threads it uses. With `%command% -j4` in the launch options, our M5 Pro used about 13% less CPU (2.33 cores instead of 2.68) and 10% less CPU power. Frames came out a little less evenly, and we haven't tried it on a Mac where the game is short of CPU, so justOnMac doesn't add it for you. Don't go below `-j3`: the game can hang while it starts.
- **Fast starts kept more often:** the launcher used to forget its fast start after some Mac restarts and install checks, even if nothing that matters had changed. Now it keeps it.

The numbers are from the in-engine part of the game's opening, the cutscene on the plane and the battle on its wing. The time to reach the screen starts when the game gets the image it will draw the frame's last step into (its Metal drawable), and ends when macOS says the frame was shown (`presentedTime`). It's only part of the delay between pressing a button and seeing the result: any wait before that step isn't counted, and we didn't measure the whole delay. A repeated frame is one that stayed on the screen for more than one refresh. The FPS figures also use the times when frames were shown. Earlier release notes used the times when the game finished them, so their 1% lows can't be compared with these. Each run was the same 108 seconds, run one after the other, alternating versions. We left out two runs, one of each version, that something else on the Mac disturbed.
