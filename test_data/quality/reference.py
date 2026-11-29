"""Reference scores for the Rust port in crates/gamersequalizer-mic-chain/src/quality.rs.

The upstream scorers' logic (DNSMOS/dnsmos_local.py, AECMOS/AECMOS_local/aecmos.py from
github.com/microsoft/DNS-Challenge and AEC-Challenge, © Microsoft Corporation, MIT: see
LICENSE-MIT-Microsoft next to this file) on the inputs of the parity tests.
Needs numpy, soundfile, librosa and onnxruntime in a venv:
    python -I test_data/quality/reference.py
"""

import pathlib

import librosa
import numpy as np
import onnxruntime as ort
import soundfile as sf

HERE = pathlib.Path(__file__).resolve().parent
SPEECH = HERE.parent / "denoise" / "speech_clean.wav"


def dnsmos(audio_48k):
    fs = 16000
    audio = librosa.resample(audio_48k, orig_sr=48000, target_sr=fs)
    len_samples = int(9.01 * fs)
    while len(audio) < len_samples:
        audio = np.append(audio, audio)
    session = ort.InferenceSession(str(HERE / "dnsmos_sig_bak_ovr.onnx"))
    scores = []
    for idx in range(int(np.floor(len(audio) / fs) - 9.01) + 1):
        seg = audio[int(idx * fs) : int((idx + 9.01) * fs)]
        if len(seg) < len_samples:
            continue
        sig, bak, ovr = session.run(None, {"input_1": seg.astype("float32")[np.newaxis, :]})[0][0]
        scores.append(
            [
                np.poly1d([-0.08397278, 1.22083953, 0.0052439])(sig),
                np.poly1d([-0.13166888, 1.60915514, -0.39604546])(bak),
                np.poly1d([-0.06766283, 1.11546468, 0.04602535])(ovr),
            ]
        )
    return np.mean(scores, axis=0)


def aecmos(talk_type, lpb, mic, enh):
    n = min(len(lpb), len(mic), len(enh), 20 * 48000)

    def mel(x):
        # Trained with librosa 0.9, which padded centred frames by reflection.
        s = librosa.feature.melspectrogram(y=x[:n], sr=48000, n_fft=1537, hop_length=768, n_mels=160, pad_mode="reflect")
        return ((librosa.power_to_db(s, ref=np.max) + 40) / 40).T

    ne_st, fe_st = {"nst": (1, 0), "st": (0, 1), "dt": (0, 0)}[talk_type]

    def marked(x, one):
        rows = mel(x)
        return np.concatenate((rows, np.ones((20, 160)) * one, np.zeros((20, 160))))

    feats = np.stack((marked(lpb, 1 - ne_st), marked(mic, 1 - fe_st), marked(enh, 1)))[np.newaxis].astype(np.float32)
    session = ort.InferenceSession(str(HERE / "aecmos_48k_Run_1668423760_Stage_0.onnx"))
    echo, other = session.run(None, {"input": feats, "h0": np.zeros((4, 1, 96), np.float32)})[0]
    return echo, other


def echo_of(x):
    """As `echo_of` in quality.rs: 10 ms late, 10 dB down, one-pole low-pass."""
    y = np.zeros(len(x), np.float32)
    lp = np.float32(0)
    for i in range(480, len(x)):
        lp += np.float32(0.5) * (x[i - 480] - lp)
        y[i] = np.float32(0.316) * lp
    return y


def noise_floor(n):
    """As `noise_floor` in quality.rs: an LCG's white noise at about -70 dBFS RMS."""
    state, out = 1, np.zeros(n, np.float32)
    for i in range(n):
        state = (state * 1664525 + 1013904223) & 0xFFFFFFFF
        out[i] = ((state >> 8) / 16777216.0 * 2 - 1) * 0.000548
    return out


speech, rate = sf.read(SPEECH, dtype="float32")
assert rate == 48000
print("DNSMOS speech_clean (sig bak ovrl):", dnsmos(speech))
mic = echo_of(speech)
print("AECMOS far end alone, echo kept (echo other):", aecmos("st", speech, mic, mic))
print("AECMOS far end alone, cancelled (echo other):", aecmos("st", speech, mic, noise_floor(len(mic))))
