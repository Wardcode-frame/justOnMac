## justOnMac v0.4.2: frames reach the screen sooner

To update, run justOnMac again with either install option. It downloads the updates, then closes Steam to install them.

| High graphics, the game's opening, one M5 Pro with a 120 Hz display | v0.4.1 (8 runs) | v0.4.2 (3 runs) |
|---|---|---|
| Time for a frame to reach the screen, typical | 32.8 ms | **7.1 ms** |
| Repeated frames, per minute | **0.1** | 2.6 |
| 1% low FPS, on the screen | **119.6** | 115.0 |
| 0.1% low FPS, on the screen | **116.4** | 83.8 |
| Average FPS | 120.0 | 119.9 |
| CPU use | 2.67 cores | 2.68 cores |
| CPU power | about 7 W | about 7 W |
| Memory | about 6.2 GB | about 6.2 GB |

- **Frame pacing:** v0.4.1 held the game to the display's refresh rate with Bridgeplay's frame limit. That turns VSync on, which stops tearing, but it also lets finished frames wait in a queue. justOnMac now paces the game itself. It keeps VSync on, learns when the display refreshes and how long the game's frames need, and times each frame for the refresh it's meant for.
- **The tradeoff:** v0.4.1's queue also hid frames that ran late. With almost no queue, a late frame is more likely to show, as a repeat of the frame before it. After one, justOnMac starts frames about two refreshes ahead for about 3 seconds at 120 Hz, to hide the next one. Even so, v0.4.2 shows frames slightly less evenly than v0.4.1, in return for much less delay. If you prefer v0.4.1's limit, add `BRIDGEPLAY_FPS_LIMIT=display %command%` to the game's launch options in Steam.
- **Your choices are kept:** a frame limit you chose in Steam's launch options, in Bridgeplay's in-game sidebar or in its game files is used instead of the pacer. One you turn on in the sidebar while playing takes over straight away. Frame generation and Bridgeplay's sustained performance mode (`SUSTAINED=1`) keep Bridgeplay's own limit. Bridgeplay's VSync setting (`VSYNC=1`) doesn't, because the pacer has VSync on anyway. To turn the limit off, add `BRIDGEPLAY_FPS_LIMIT_OFF=1 %command%` to the game's launch options in Steam. The screen may then tear a little.
- **Bridgeplay's settings files:** justOnMac now follows Bridgeplay's own rules for which files count, so a file that Bridgeplay ignores, such as one that's too large, no longer affects the frame limit.
- **Safer fast starts:** the launcher starts the game quickly by repeating the last start that Bridgeplay prepared. It's now stricter about when that's safe. Bridgeplay does all of its usual steps again after the game crashes, and when the game's Wine files, the links in its app, drive S: or any other file that Bridgeplay would repair has changed. That start takes longer, and later ones are fast again.
- **Fast starts kept more often:** the launcher used to forget its fast start after some Mac restarts and install checks, even if nothing that matters had changed. Now it keeps it.

The numbers are from the in-engine part of the game's opening, the cutscene on the plane and the battle on its wing. The time to reach the screen starts when the game gets the image it will draw the frame's last step into (its Metal drawable), and ends when macOS says the frame was shown (`presentedTime`). It's only part of the delay between pressing a button and seeing the result: any wait before that step isn't counted, and we didn't measure the whole delay. A repeated frame is one that stayed on the screen for more than one refresh. The FPS figures also use the times when frames were shown. Earlier release notes used the times when the game finished them, so their 1% lows can't be compared with these.
