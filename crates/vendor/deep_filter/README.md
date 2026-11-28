# deep_filter (fork)

DeepFilterNet 3 inference for the mic chain (`gamersequalizer-mic-chain`, `ai_denoiser`).

| What      | Value                                                                                       |
| --------- | ------------------------------------------------------------------------------------------- |
| Upstream  | [Rikorose/DeepFilterNet](https://github.com/Rikorose/DeepFilterNet) `libDF`, rev `d375b2d`  |
| License   | MIT OR Apache-2.0 (`LICENSE`, `LICENSE-MIT`, `LICENSE-APACHE`, unchanged from upstream)      |
| Model     | `models/DeepFilterNet3_onnx.tar.gz` from the same rev, embedded with `include_bytes!`        |
| Model hash| SHA-256 `c94d91f70911001c946e0fabb4aa9adc37045f45a03b56008cb0c8244cb63616`                    |

## Why a fork

Upstream pins tract `^0.21.4` (and breaks on newer 0.21.x), while DPDFNet already runs on tract 0.23.
Keeping both meant two tract versions in the APO DLL, and DFN3 on the slower one.

## Changes against upstream

- Only `lib.rs`, `transforms.rs` (without the rubato resampling), `tract.rs` and our `f16_weights.rs`
  are kept. Dataset, training, `logging.rs` (`crossbeam-channel`), C API, WASM, binaries and the
  upstream tests are left out. The features are reduced to `tract` and `default-model`.
- `tract.rs` is ported to tract 0.23 (API renames only, see the git history of this file), adds
  `f16_weights` conversion for matrix-vector ops, and adds `DfTract::reset` (clearing tract states,
  rolling buffers and `DFState` overlap-add buffers while keeping learned room normalization).
- `band_unit_norm` / `band_unit_norm_t` clamp the smoothing state to `1e-30` so prolonged digital
  silence cannot underflow to `0 / 0 = NaN` under FTZ or decay into x86 subnormals.
- The model path points at `models/` in this directory.

Check after any change to this crate or to tract: `ai_denoiser::tests::dfn3_reference` compares the
output against a saved reference.
