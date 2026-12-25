## justOnMac v0.4.2: smoother frames

To update, run justOnMac again with either install option. It downloads the updates, then closes Steam to install them.

| High graphics, opening battle, one M5 Pro with a 120 Hz display | v0.4.1 | v0.4.2 |
|---|---|---|
| Frames over 12.5 ms (missed a refresh), per minute | 48.7 | **5.0** |
| Frames over 17.5 ms, per minute | 7.3 | **2.5** |
| 1% low FPS | 66.7 | **99.4** |
| 0.1% low FPS | 42.4 | **60.3** |
| 99.9th percentile frame time | 17.8 ms | **10.8 ms** |
| Frame time variation (SD) | 0.89 ms | **0.49 ms** |
| 1% low FPS in the worst run | 51.7 | **95.9** |
| Average FPS | 119.3 | 119.9 |
| CPU use | 2.67 cores | 2.68 cores |

- **Frame pacing:** v0.4.1 held the game to the display's refresh rate with Bridgeplay's frame limit, which turns VSync back on. A frame that ran even slightly late then waited for the next refresh, so at 120 Hz a 9 ms frame showed as a 16.7 ms one. justOnMac now paces the game itself: it waits for each frame's turn before the game starts it, without VSync, so a late frame shows as soon as it's ready. CPU use is the same as v0.4.1.
- **Your choices are kept:** a frame limit you chose in Steam's launch options, in Bridgeplay's in-game sidebar or in its game files, frame generation, and VSync you turned on all keep Bridgeplay's own limit, as before. To turn the limit off, add `BRIDGEPLAY_FPS_LIMIT_OFF=1 %command%` to the game's launch options in Steam.

The numbers are from the in-engine part of the game's opening, the cutscene on the plane and the battle on its wing, from 7 runs of v0.4.1 and 4 of v0.4.2, with the two taking turns. The table pools every frame of each version's runs. Average FPS is held to the display's 120 Hz, and starting and closing the game take as long as before.
