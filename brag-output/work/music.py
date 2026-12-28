"""Render a 24.000s, 48kHz stereo, 118 BPM E-minor percussive soundtrack for t0."""
import wave
from pathlib import Path
import numpy as np

OUT = Path(__file__).resolve().parent / "music.wav"
SR = 48000
DUR = 24.0
BPM = 118.0
BEAT = 60.0 / BPM
STEP = BEAT / 4.0  # 16th note
N = int(SR * DUR)  # 1,152,000 exact samples
rng = np.random.default_rng(7)

left = np.zeros(N, dtype=np.float64)
right = np.zeros(N, dtype=np.float64)
kick_env = np.zeros(N, dtype=np.float64)


def add(start_s, sig, pan=0.0):
    s = int(round(start_s * SR))
    if s >= N or len(sig) == 0:
        return
    if s < 0:
        sig = sig[-s:]
        s = 0
    end = min(N, s + len(sig))
    chunk = sig[: end - s]
    gl = np.cos((pan + 1.0) * np.pi / 4.0)
    gr = np.sin((pan + 1.0) * np.pi / 4.0)
    left[s:end] += chunk * gl
    right[s:end] += chunk * gr


def onepole_lp(x, cutoff_hz):
    a = np.exp(-2.0 * np.pi * cutoff_hz / SR)
    y = np.empty_like(x)
    acc = 0.0
    for i in range(len(x)):
        acc = (1.0 - a) * x[i] + a * acc
        y[i] = acc
    return y


def onepole_hp(x, cutoff_hz):
    return x - onepole_lp(x, cutoff_hz)


def make_kick(gain=0.82):
    L = int(0.16 * SR)
    tt = np.arange(L) / SR
    freq = 52.0 + 73.0 * np.exp(-tt * 42.0)
    phase = 2.0 * np.pi * np.cumsum(freq) / SR
    env = np.exp(-tt * 22.0) * np.clip(tt / 0.002, 0.0, 1.0)
    click = onepole_hp(rng.standard_normal(int(0.006 * SR)), 2500.0) * np.exp(-np.arange(int(0.006 * SR)) / (0.0018 * SR)) * 0.16
    out = np.sin(phase) * env * gain
    out[: len(click)] += click
    return out, env


def make_bass(freq, dur_s=0.16, gain=0.42):
    L = int(dur_s * SR)
    tt = np.arange(L) / SR
    env = np.clip(tt / 0.004, 0.0, 1.0) * np.exp(-tt * (8.5 if dur_s < 0.18 else 6.0))
    tone = np.sin(2.0 * np.pi * freq * tt) + 0.28 * np.sin(4.0 * np.pi * freq * tt)
    tone = onepole_lp(tone, 260.0)
    return tone * env * gain


def make_hat(open_hat=False, gain=0.14):
    dur_s = 0.085 if open_hat else 0.028
    L = int(dur_s * SR)
    tt = np.arange(L) / SR
    noise = onepole_hp(rng.standard_normal(L), 7000.0)
    env = np.exp(-tt * (28.0 if open_hat else 120.0)) * np.clip(tt / 0.001, 0.0, 1.0)
    return noise * env * gain


def make_rim(gain=0.22):
    L = int(0.045 * SR)
    tt = np.arange(L) / SR
    body = np.sin(2.0 * np.pi * 1850.0 * tt) * 0.6 + np.sin(2.0 * np.pi * 3100.0 * tt) * 0.4
    noise = onepole_hp(rng.standard_normal(L), 2200.0) * 0.35
    env = np.exp(-tt * 95.0)
    return (body + noise) * env * gain


def make_click(freq=2400.0, gain=0.20):
    L = int(0.022 * SR)
    tt = np.arange(L) / SR
    sig = (np.sin(2.0 * np.pi * freq * tt) * 0.7 + onepole_hp(rng.standard_normal(L), 3200.0) * 0.3) * np.exp(-tt * 180.0)
    return sig * gain


def make_glint(gain=0.16):
    L = int(0.14 * SR)
    tt = np.arange(L) / SR
    sig = (np.sin(2.0 * np.pi * 2637.0 * tt) * 0.55 + np.sin(2.0 * np.pi * 3951.0 * tt) * 0.45) * np.exp(-tt * 28.0) * np.clip(tt / 0.003, 0.0, 1.0)
    return sig * gain


def make_riser(dur_s=0.32, gain=0.16):
    L = int(dur_s * SR)
    tt = np.linspace(0.0, 1.0, L)
    noise = rng.standard_normal(L)
    bp = onepole_lp(onepole_hp(noise, 700.0), 4200.0)
    return bp * (tt ** 2.2) * (1.0 - np.clip((tt - 0.96) / 0.04, 0.0, 1.0)) * gain


def make_note(freq, dur_s=0.22, gain=0.22):
    L = int(dur_s * SR)
    tt = np.arange(L) / SR
    sig = (np.sin(2.0 * np.pi * freq * tt) + 0.25 * np.sin(4.0 * np.pi * freq * tt)) * np.exp(-tt * 16.0) * np.clip(tt / 0.003, 0.0, 1.0)
    return sig * gain


# Separate bass bus for clean sidechain ducking around kick
bass_bus = np.zeros(N, dtype=np.float64)


def add_bass(start_s, sig):
    s = int(round(start_s * SR))
    if s < 0 or s >= N:
        return
    end = min(N, s + len(sig))
    bass_bus[s:end] += sig[: end - s]


E1, G1, B1 = 41.203, 48.999, 61.735

kick_wave, k_env = make_kick(0.76)

# 11 full bars + 3 beats (beats 0..47)
for beat_idx in range(47):
    bt = beat_idx * BEAT
    bar = beat_idx // 4
    step_in_bar = beat_idx % 4

    # Kick pattern
    play_kick = False
    if beat_idx < 4 and step_in_bar in (0, 2):
        play_kick = True
    elif 4 <= beat_idx < 26:
        play_kick = True
    elif 26 <= beat_idx < 32 and step_in_bar == 0:
        play_kick = True
    elif 32 <= beat_idx < 43:
        play_kick = True
    elif beat_idx in (43, 46):
        play_kick = True

    if play_kick:
        add(bt, kick_wave, pan=0.0)
        s = int(round(bt * SR))
        end = min(N, s + len(k_env))
        kick_env[s:end] = np.maximum(kick_env[s:end], k_env[: end - s])

    # Rim on beats 2 & 4 during active groove
    if (8 <= beat_idx < 26 or 32 <= beat_idx < 40) and step_in_bar in (1, 3):
        add(bt, make_rim(0.18), pan=0.08)

    # Offbeat hats & ghost ticks
    if 8 <= beat_idx < 40 and beat_idx not in (26, 27, 28, 29):
        add(bt + 2 * STEP, make_hat(open_hat=(step_in_bar == 3 and bar % 2 == 1), gain=0.12), pan=-0.18)
        add(bt + 3 * STEP, make_hat(open_hat=False, gain=0.055), pan=0.14)

    # Syncopated E1 / G1 / B1 bass
    if 4 <= beat_idx < 26 or 32 <= beat_idx < 42:
        if beat_idx in (26, 27, 28, 29):
            continue
        root = E1 if bar % 4 in (0, 1) else (G1 if bar % 4 == 2 else B1)
        if step_in_bar == 0:
            add_bass(bt + 2 * STEP, make_bass(root, 0.14, 0.44))
        elif step_in_bar == 1:
            add_bass(bt + 2 * STEP, make_bass(root, 0.12, 0.34))
        elif step_in_bar == 2:
            add_bass(bt + 1 * STEP, make_bass(root, 0.15, 0.38))
        elif step_in_bar == 3:
            add_bass(bt + 2 * STEP, make_bass(G1 if root == E1 else root, 0.11, 0.30))

# Sidechain bass ~3dB around kick (mono low end centered)
duck = 1.0 - 0.32 * np.clip(kick_env, 0.0, 1.0)
bass_bus *= duck
left += bass_bus * 0.7071
right += bass_bus * 0.7071

# Scene-synced mechanical UI cues, risers, and glints (exact frame / 30s)
add(0.0, make_click(2600.0, 0.18), -0.05)       # S01 'Your terminal.'
add(31 / 30.0, make_click(2900.0, 0.22), 0.05)  # S01 'Zero harness.'
add(53 / 30.0, make_glint(0.16), 0.15)          # Glint 1
add(61 / 30.0, make_click(1900.0, 0.20), 0.0)   # S02 icon settle hit
add(112 / 30.0, make_riser(0.30, 0.15), 0.0)    # sweep into S03 workspace
add(236 / 30.0, make_click(2200.0, 0.18), -0.1) # S04 focus lock
add(252 / 30.0, make_click(3200.0, 0.22), 0.1)  # S04 APPR transition
for fr in (305, 313, 321):
    add(fr / 30.0, make_click(2100.0 + (fr - 305) * 45, 0.12), -0.08)
add(385 / 30.0, make_riser(0.38, 0.18), 0.0)    # into S06 white cut-in
add(397 / 30.0, make_rim(0.28), 0.0)            # Frame 397 pure white snap
add(443 / 30.0, make_click(1400.0, 0.26), 0.18) # Button press
add(458 / 30.0, make_note(659.25, 0.24, 0.22), 0.1)   # E5 confirm
add(458 / 30.0 + 0.09, make_note(987.77, 0.30, 0.20), 0.16)  # B5 confirm
add(488 / 30.0, make_click(2000.0, 0.18), -0.12)      # S07 split
for fr in (534, 549, 565):
    add(fr / 30.0, make_click(2500.0, 0.10), 0.06)    # transcript reveals
add(595 / 30.0, make_glint(0.15), -0.15)              # Glint 2
add(656 / 30.0, make_rim(0.30), 0.0)                  # Frame 656 white outro snap
add(687 / 30.0, make_glint(0.18), 0.0)                # Final glint
add(687 / 30.0, make_note(659.25, 0.45, 0.12), -0.06)
add(687 / 30.0 + 0.04, make_note(987.77, 0.55, 0.10), 0.06)

# Controlled final tail (last 180ms only — no global 1.5s fade)
tail_n = int(0.18 * SR)
tail = np.linspace(1.0, 0.0, tail_n)
left[-tail_n:] *= tail
right[-tail_n:] *= tail

# Soft saturation + safe peak normalization (-1.2 dBTP headroom)
stereo = np.stack([left, right], axis=1)
stereo = np.tanh(stereo * 1.18) / np.tanh(1.18)
peak = np.max(np.abs(stereo))
if peak > 0:
    stereo *= 0.87 / peak

with wave.open(str(OUT), "wb") as w:
    w.setnchannels(2)
    w.setsampwidth(2)
    w.setframerate(SR)
    w.writeframes((stereo * 32767.0).astype(np.int16).tobytes())

print(f"Wrote {OUT} ({DUR:.3f}s, {N} samples, {BPM:.0f} BPM)")
