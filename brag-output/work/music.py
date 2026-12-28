"""Render a 20 s 96 BPM matte-graphite soundtrack for Terminal Zero (t0) v0.2.0."""
import wave
from pathlib import Path
import numpy as np

OUT = Path(__file__).resolve().parent / "music.wav"
SR, DUR, BPM = 44100, 20.0, 96
BEAT = 60.0 / BPM
N = int(SR * DUR)
t = np.arange(N) / SR
rng = np.random.default_rng(42)


def hz(midi):
    return 440.0 * 2 ** ((midi - 69) / 12)


def lowpass(x, cutoff):
    a = np.exp(-2 * np.pi * cutoff / SR)
    y = np.empty_like(x)
    acc = 0.0
    for i, v in enumerate(x):
        acc = (1 - a) * v + a * acc
        y[i] = acc
    return y


def env(start, attack, hold, release):
    e = np.zeros(N)
    s = int(start * SR)
    a, h, r = int(attack * SR), int(hold * SR), int(release * SR)
    seg = np.concatenate([
        np.linspace(0, 1, max(a, 1)),
        np.ones(max(h, 0)),
        np.linspace(1, 0, max(r, 1)),
    ])
    seg = seg[: max(0, N - s)]
    e[s : s + len(seg)] = seg
    return e


# Dark, calm tech progression (A minor 9 -> F maj7 -> C maj9 -> G sus4 -> C maj9)
CHORDS = [
    (0.0, [45, 52, 55, 59, 64]),
    (3.2, [41, 48, 52, 57, 60]),
    (7.2, [48, 55, 59, 62, 64]),
    (11.8, [43, 50, 55, 57, 62]),
    (15.6, [48, 55, 59, 62, 67]),
]

pad = np.zeros(N)
for i, (start, notes) in enumerate(CHORDS):
    end = CHORDS[i + 1][0] if i + 1 < len(CHORDS) else DUR
    e = env(start, 0.75, max(0.0, end - start - 0.35), 1.35)
    for m in notes:
        f = hz(m)
        for det in (-0.1, 0.0, 0.1):
            pad += e * np.sin(2 * np.pi * f * (1 + det / 100) * t + rng.uniform(0, 6.28)) / len(notes)
pad = lowpass(pad, 1200) * 0.24
pad *= np.clip(t / 1.0, 0, 1)

# Subtle plucked synth pulse from reveal (3.2s) to outro (15.6s)
pluck = np.zeros(N)
def add_pluck(at, m, vel=1.0):
    s = int(at * SR)
    L = int(0.85 * SR)
    if s >= N:
        return
    tt = np.arange(min(L, N - s)) / SR
    f = hz(m)
    tone = np.sin(2 * np.pi * f * tt) + 0.3 * np.sin(4 * np.pi * f * tt)
    pluck[s : s + len(tt)] += vel * tone * np.exp(-tt * 7.2) * np.clip(tt / 0.004, 0, 1)

step = BEAT / 2
at = 3.2
k = 0
while at < 15.5:
    chord = [c for c in CHORDS if c[0] <= at][-1][1]
    notes = [n + 12 for n in chord[1:]]
    pat = [0, 2, 1, 3, 2, 0, 3, 1]
    add_pluck(at, notes[pat[k % 8] % len(notes)], 0.75 if k % 2 == 0 else 0.45)
    at += step
    k += 1

for j, m in enumerate([60, 64, 67, 71, 74]):
    add_pluck(15.6 + j * 0.18, m, 0.65 - j * 0.08)
pluck = lowpass(pluck, 2800) * 0.10

# Tight muted kick pulse on beat from reveal to 15.6s
kick = np.zeros(N)
b = 3.2
while b < 15.5:
    s = int(b * SR)
    L = int(0.22 * SR)
    tt = np.arange(L) / SR
    kick[s : s + L] += np.sin(2 * np.pi * (48 + 34 * np.exp(-tt * 34)) * tt) * np.exp(-tt * 16)
    b += BEAT
kick *= 0.18

# Subtle filtered whooshes on scene cuts + pitched UI ticks
fx = np.zeros(N)
for cut in (3.2, 7.2, 11.8, 15.6):
    s = int((cut - 0.38) * SR)
    L = int(0.62 * SR)
    noise = rng.standard_normal(L)
    shaped = lowpass(noise, 820) - lowpass(noise, 160)
    tt = np.linspace(0, 1, L)
    fx[s : s + L] += shaped * np.sin(np.pi * tt) ** 2 * 0.85

def add_tick(at, m=84, vol=0.9):
    s = int(at * SR)
    L = int(0.09 * SR)
    tt = np.arange(L) / SR
    fx[s : s + L] += vol * np.sin(2 * np.pi * hz(m) * tt) * np.exp(-tt * 65)

add_tick(1.45, 79, 0.9)   # Hook contrast line
add_tick(9.1, 86, 1.1)    # Hook flips pane to APPR
add_tick(13.4, 88, 1.2)   # Mobile Approve tap
add_tick(13.52, 91, 0.8)  # Confirm chime
for at in (16.2, 16.55, 16.9):
    add_tick(at, 84, 0.65)
fx = lowpass(fx, 4800) * 0.08

mix = pad + pluck + kick + fx
mix *= np.clip((DUR - t) / 1.5, 0, 1)
mix = np.tanh(mix * 1.25) / np.tanh(1.25)
mix *= 0.74 / np.max(np.abs(mix))
stereo = np.stack([mix, np.roll(mix, int(0.003 * SR))], axis=1)

with wave.open(str(OUT), "wb") as w:
    w.setnchannels(2)
    w.setsampwidth(2)
    w.setframerate(SR)
    w.writeframes((stereo * 32767).astype(np.int16).tobytes())
print(f"Wrote {OUT} ({DUR}s)")
