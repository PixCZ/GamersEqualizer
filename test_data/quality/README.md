# Speech-quality scorers

Used by `crates/gamersequalizer-mic-chain/src/quality.rs` (test-only, never shipped). All three
models estimate listener ratings from 1 to 5.

| File                                     | Scores                                                        | Licence   |
| ---------------------------------------- | ------------------------------------------------------------- | --------- |
| `dnsmos_sig_bak_ovr.onnx`                | DNSMOS P.835 (16 kHz): SIG (voice), BAK (noise), OVRL         | CC BY 4.0 |
| `sigmos_48k_1697718653.onnx`             | SIGMOS P.804 (48 kHz): COL, DISC, LOUD, NOISE, REV, SIG, OVRL | MIT       |
| `aecmos_48k_Run_1668423760_Stage_0.onnx` | AECMOS 48 kHz: echo left, other degradation                   | MIT       |

| File                                     | SHA-256                                                            |
| ---------------------------------------- | ------------------------------------------------------------------ |
| `dnsmos_sig_bak_ovr.onnx`                | `269FBEBDB513AA23CDDFBB593542ECC540284A91849AC50516870E1AC78F6EDD` |
| `sigmos_48k_1697718653.onnx`             | `F939DCC1945055A435565B4369E27DAFD0F87DF3CEA4E2FF6EB81225E52CC53B` |
| `aecmos_48k_Run_1668423760_Stage_0.onnx` | `B57BC007046D7230008AD2B802CB378F998FF3D96BE074389A4D07533B7D4AAF` |

## Sources and licences

The files in this folder keep their own licences; the project's GPL does not cover them.

- `dnsmos_sig_bak_ovr.onnx`: © Microsoft Corporation. It is `DNSMOS/DNSMOS/sig_bak_ovr.onnx` from
  [microsoft/DNS-Challenge](https://github.com/microsoft/DNS-Challenge/tree/master/DNSMOS/DNSMOS),
  unchanged. That repository licenses its content under
  [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/) (its `LICENSE`) and its code under MIT
  (its `LICENSE-CODE`). The model names no licence of its own, so it is used as content under
  CC BY 4.0. It is provided as is, without warranties (CC BY 4.0, section 5).
- `sigmos_48k_1697718653.onnx`: © Microsoft Corporation, MIT
  ([`LICENSE-MIT-Microsoft`](LICENSE-MIT-Microsoft)). It is
  `ICASSP2024/sigmos/model-sigmos_1697718653_41d092e8-epo-200.onnx` from
  [microsoft/SIG-Challenge](https://github.com/microsoft/SIG-Challenge/tree/main/ICASSP2024/sigmos),
  renamed, bytes unchanged. `quality.rs` inlines its single `If_53` rank-check node in memory when
  loading so `tract` can lower it; the file stays as published.
- `aecmos_48k_Run_1668423760_Stage_0.onnx`: © Microsoft Corporation, MIT
  ([`LICENSE-MIT-Microsoft`](LICENSE-MIT-Microsoft)). It is `AECMOS/AECMOS_local/Run_1668423760_Stage_0.onnx`
  from [microsoft/AEC-Challenge](https://github.com/microsoft/AEC-Challenge/tree/main/AECMOS/AECMOS_local),
  renamed, bytes unchanged; MIT is that repository's only licence. `quality.rs` patches its last
  `Squeeze` in memory when it loads it; the file stays as published.
- `quality.rs` and `reference.py` port the scoring logic of `DNSMOS/dnsmos_local.py` (DNS-Challenge,
  MIT), `ICASSP2024/sigmos/sigmos.py` (SIG-Challenge, MIT) and `AECMOS/AECMOS_local/aecmos.py`
  (AEC-Challenge, MIT), all © Microsoft Corporation: the windows, polynomial fits, compressed STFT,
  mel features and scenario markers. `LICENSE-MIT-Microsoft` is their licence text.

Papers the upstream READMEs ask to cite when publishing results:

- Reddy et al., "DNSMOS P.835: A non-intrusive perceptual objective speech quality metric to evaluate
  noise suppressors", ICASSP 2022.
- Ristea et al., "ICASSP 2024 Speech Signal Improvement Challenge", ICASSP 2024.
- Purin et al., "AECMOS: A speech quality assessment metric for echo impairment", arXiv:2110.03010.

## Limits

- DNSMOS runs at 16 kHz: it does not hear anything above 8 kHz (sibilants, the top of a 48 kHz
  voice), and it was trained on noise suppressors, not on gates or limiters.
- AECMOS rates each of its three signals against its own peak, so it does not hear absolute level:
  an echo made quieter but otherwise unchanged rates the same as the echo.
- AECMOS rates at most the first 20 s of a clip.

## Reference values

`reference.py` runs the upstream scorers' logic (`DNSMOS/dnsmos_local.py`,
`AECMOS/AECMOS_local/aecmos.py`) with onnxruntime on the parity tests' inputs; their expected values
come from it. It needs numpy, soundfile, librosa and onnxruntime in a venv:

```
python -I test_data/quality/reference.py
```
