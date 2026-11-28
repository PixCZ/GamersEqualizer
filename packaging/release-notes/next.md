## Lighter on your CPU

Your microphone's noise suppression now uses a good deal less of your processor, and the strongest
noise model no longer swallows the start of your words. More of your CPU stays with the game, and
the strongest model is now a realistic pick for long sessions.

- **AI noise suppression costs less.** About 25 % less processor time for the strongest model, 13 %
  for the default one and 22 % for the lightest.
- **The strongest model keeps your first syllable.** After a pause it used to cut the start of
  the next word, most of all in a quiet room; now the word comes through whole.
- **Your voice leveler learns over speakers too.** With the echo canceller working against your
  speakers, the leveler used to hear almost none of your voice and stayed quiet; it now learns your
  loudness there as it does on a headset.
- **The echo canceller settles faster after a change.** Moved your speakers or switched devices since
  the last session? It finds the new echo timing sooner instead of holding on to the old one.

**Also:** the window opens a little faster.

### Removed

Sonar presets that a SteelSeries GG update brings are no longer added on their own. Click **Import
from Sonar DB** on the Game EQ page to bring them in; a profile you changed is kept in the deleted
folder first, as before.

### Updating

Unpack the ZIP, start `gamersequalizer.exe` and click **Update**. Your settings and profiles stay.
Then update the effect in Windows when the app asks (the tray panel has an **Update** button for it):
until then the microphone runs without its processing.
