# nnnoiseless (fork)

The 2017 RNNoise network for the mic chain (`ai_denoiser/voice.rs`): the voice probability behind
`out_net` and `ClickRescue`'s detector, and the RNNoise denoiser itself.

| What     | Value                                                                              |
| -------- | ---------------------------------------------------------------------------------- |
| Upstream | [jneem/nnnoiseless](https://github.com/jneem/nnnoiseless) 0.5.2 (crates.io)        |
| License  | BSD-3-Clause (`COPYING`, `AUTHORS`, unchanged from upstream)                       |
| Model    | `src/weights.rnn`, upstream's built-in network, embedded with `include_bytes!`     |

## Why a fork

`out_net` and `ClickRescue` only read the voice probability and threw the denoised audio away, yet
`process_frame` ran the whole network, the pitch filter and the synthesis for it. Upstream has no
call that returns the probability alone.

## Changes against upstream

- Library only: the CLI, the C API, the training scripts and the examples are left out, and with
  them the `bin` / `capi` features and their dependencies.
- `realfft` + `std::sync::OnceLock` instead of `easyfft` + `once_cell`: preallocates the FFT plans
  once and keeps the scratch buffer on `DenoiseFeatures`, removing `easyfft` / `generic_singleton`
  / `anymap3` / `array-init` (and `parking_lot` in the APO DLL) from the real-time path.
- `DenoiseState::voice_probability` (`denoise.rs`) and `RnnState::compute_vad` (`rnn.rs`): run the
  frame analysis, `input_dense`, `vad_gru` and `vad_output` only. They skip `noise_gru`,
  `denoise_gru` and `denoise_output` (95 % of the network's multiply-adds), the pitch filter, the
  gains and the inverse FFT. The state they skip never feeds the analysis or the VAD, so the
  probability is the same as `process_frame`'s, bit for bit.
- Outside the workspace and its lints, like the other forks; upstream's two `unsafe` casts (`f32`
  arrays as `Complex<f32>`) are kept as they are.

Check after any change: `cargo test --release --manifest-path crates/vendor/nnnoiseless/Cargo.toml`
(`voice_probability_matches_process_frame` compares both calls bit for bit over 80 frames with
silent ones among them); `scripts/check.ps1` runs it.
