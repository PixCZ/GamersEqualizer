## Faster, clearer microphone

Your voice reaches teammates sooner. The two stronger noise-suppression models add 10 ms less
delay, and the strongest one holds onto quiet speech and word endings much better without letting
background noise back in.

- **10 ms less delay.** On microphones set to 48 kHz, DeepFilterNet 3 now adds 45 ms and DPDFNet
  60 ms with **Protect word onsets** on (30 and 50 ms with it off). RNNoise drops to 10 ms with the
  protection off and stays at 35 ms with it on.
- **Clearer word endings on DPDFNet.** Soft syllables, quiet whispers and trailing sounds over a
  loud keyboard come through much more cleanly, while pauses stay just as silent.
- **Quiet microphones stay audible on DPDFNet.** When the voice leveler boosts a quiet mic, DPDFNet
  now keeps whispers and soft speech instead of muting them out.

### Updating

Unpack the ZIP, start `gamersequalizer.exe` and click **Update**. Your settings and profiles stay.
Then update the effects in Windows when the app asks (the tray panel has an **Update** button for it).
