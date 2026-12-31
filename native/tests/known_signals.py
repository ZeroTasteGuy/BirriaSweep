"""Does the sweep show what is on the air? Builds radio scenes with known signals, captures them the
way the stick does (tuned step by step, filter sag, DC notch), runs them through the native bridge,
stitches the rows like the page does and compares the picture with the truth.

Usage:  python known_signals.py [path of birria-bridge]        needs numpy
"""
import json, struct, subprocess, sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import numpy as np

exe = sys.argv[1] if len(sys.argv) > 1 else str(Path(__file__).resolve().parents[1] / 'target/release/birria-bridge')
FFT, CAPTURE, SIGMA = 1024, 16384, 20.0
BIN = 20e6 / FFT
db = lambda p: 10 * np.log10(p)
OFFSET = db(FFT / 65536)                           # BrowSDR's reference level


class Air:
    """tones: (Hz, dBFS, first pass, last pass); bands: (centre, width, dBFS per bin above/below nothing)."""
    def __init__(self, rate, tones=(), bands=(), seed=1):
        self.rate, self.tones, self.bands = rate, tones, bands
        self.rng = np.random.default_rng(seed)
        f = np.fft.fftfreq(CAPTURE, 1 / rate)
        self.f = f
        x = np.abs(f) / (rate / 2)
        self.gain = 10 ** (-(6.5 * x ** 2 + 60 * np.maximum(0, x - 0.95)) / 20)   # sag, then the filter's edge
        self.gain[np.abs(f) < 250e3] = 0           # the DC notch

    def level(self, dbfs_per_bin):
        """Per-component sigma of white noise that shows at this level."""
        n = FFT * self.rate // 20_000_000
        return np.sqrt(10 ** ((dbfs_per_bin - OFFSET) / 10) * n / 0.375 / 2) * 8192

    def capture(self, tuned, number):
        white = lambda s: s * np.sqrt(CAPTURE) * (self.rng.standard_normal(CAPTURE) + 1j * self.rng.standard_normal(CAPTURE))
        X = white(SIGMA)
        for centre, width, level in self.bands:
            inside = np.abs(self.f + tuned - centre) < width / 2
            X = X + white(self.level(level)) * inside
        t = np.arange(CAPTURE) / self.rate
        x = np.zeros(CAPTURE, complex)
        for hz, dbfs, since, until in self.tones:
            d = hz - tuned
            if since <= number <= until and abs(d) < self.rate / 2:
                g = np.interp(d, np.fft.fftshift(self.f), np.fft.fftshift(self.gain))
                x += g * 8192 * 10 ** (dbfs / 20) * np.exp(2j * np.pi * (d * t + self.rng.random()))
        x += np.fft.ifft(X * self.gain)
        return np.clip(np.round(np.stack([x.real, x.imag], 1)), -8192, 8191).astype(np.int16)


def sweep(air, start, stop, passes, hold=lambda p: False):
    """Run the bridge's processing; returns the stitched dB line of every pass."""
    rate, span = air.rate, air.rate // 8 * 7
    n = FFT * rate // 20_000_000
    keep, shift = int(span / BIN) // 2 * 2, round(1e6 / BIN)
    count = int(np.ceil((stop - start) * 1e6 / (keep * BIN)))
    steps, data = [], []
    for p in range(passes):
        side = 1 if p % 2 else -1
        for i in range(count):
            centre = start * 1e6 + i * keep * BIN + keep // 2 * BIN
            data.append(air.capture(centre + side * shift * BIN, p).tobytes())
            steps.append({'samples': CAPTURE, 'centre': centre, 'side': side, 'hold': hold(p)})
    header = {'rate': rate, 'span': span, 'dc_offset': 2e6, 'flat_steps': 24, 'fft': FFT, 'steps': steps}
    out = subprocess.run([exe, '--dsp'], input=json.dumps(header).encode() + b'\n' + b''.join(data),
                         stdout=subprocess.PIPE, check=True).stdout
    lines = np.full((passes, count * keep), np.nan)
    at = 0
    for k in range(len(steps)):
        size = struct.unpack_from('<I', out, at)[0]
        if size:
            first = struct.unpack_from('<Q', out, at + 4)[0]
            position = (first - start * 1e6) / BIN
            assert position == int(position) == k % count * keep, 'step in the wrong place'
            lines[k // count, int(position):int(position) + keep] = np.frombuffer(out, '<f4', (size - 8) // 4, at + 12)
        at += 4 + size
    return lines, keep


mean = lambda lines: db(np.mean(10 ** (lines / 10), axis=0))
smooth = lambda x, n=65: np.convolve(np.pad(x, n // 2, 'edge'), np.ones(n) / n, 'valid')
hz_to_bin = lambda hz, start: (hz - start * 1e6) / BIN


def floor_level(rate):
    n = FFT * rate // 20_000_000
    return db(2 * SIGMA ** 2 / 8192 ** 2 * 0.375 / n) + OFFSET


def empty_band(rate, start, stop, passes):
    lines, keep = sweep(Air(rate), start, stop, passes)
    # The first shape is learned from 24 noisy steps and then refined, so look at the later passes.
    line = smooth(mean(lines[passes // 2:]))
    error = np.abs(line - floor_level(rate)).max()
    seams = [abs(line[e - 40:e].mean() - line[e:e + 40].mean()) for e in range(keep, len(line), keep)]
    assert error < 0.8 and max(seams) < 0.4, (error, max(seams))
    return f'noise floor within {error:.2f} dB of the truth everywhere, largest jump at a step edge {max(seams):.2f} dB'


def tones(rate, start, stop, passes):
    """Tones at step middles, inside both positions of the notch, at and beside step edges."""
    span, on = rate // 8 * 7, lambda hz: start * 1e6 + round((hz - start * 1e6) / BIN) * BIN
    first = start * 1e6
    places = {'step centre': on(first + span / 2), 'in the notch, lower pass': on(first + 1.5 * span - 1e6),
              'in the notch, upper pass': on(first + 1.5 * span + 1e6), 'last bin of a step': first + 2 * span - BIN,
              'first bin of the next': first + 3 * span, 'edge of the range': first + 3 * BIN,
              'between two bins': on(first + 3.4 * span) + BIN / 2, 'edge of the notch': on(first + 3.7 * span - 1e6 + 4e5)}
    worst = 0
    for strength in (-15, -40, -62):
        air = Air(rate, [(hz, strength, 0, 1e9) for hz in places.values()])
        lines, _ = sweep(air, start, stop, passes)
        line = mean(lines[passes // 2:])
        rest = np.ones(len(line), bool)
        for name, hz in places.items():
            b = hz_to_bin(hz, start)
            expected = strength - 6.02 + OFFSET - (1.42 if b % 1 else 0)
            near = slice(max(0, int(b) - 8), int(b) + 9)
            peak = near.start + int(np.argmax(line[near]))
            assert abs(peak - b) <= 0.5, (name, strength, peak, b)
            worst = max(worst, abs(line[peak] - expected))
            assert abs(line[peak] - expected) < 0.7, (name, strength, line[peak], expected)
            rest[max(0, int(b) - 60):int(b) + 61] = False
        extra = line[rest].max() - floor_level(rate)
        assert extra < 4, (strength, extra)        # nothing anywhere else: no copies, no images
    return f'{len(places)} places x 3 strengths in the right bin, level within {worst:.2f} dB, nothing elsewhere'


def bands(rate, name, start, stop, passes, signals, tolerance):
    """Wide signals such as video: right level across their width, and the floor beside them untouched."""
    lines, _ = sweep(Air(rate, bands=signals), start, stop, passes)
    line = mean(lines[passes // 2:])
    hz = start * 1e6 + np.arange(len(line)) * BIN
    truth = np.full(len(line), 10 ** (floor_level(rate) / 10))
    unsure = np.zeros(len(line), bool)
    for centre, width, level in signals:
        truth += (np.abs(hz - centre) < width / 2) * 10 ** (level / 10)
        for edge in (centre - width / 2, centre + width / 2):
            unsure |= np.abs(hz - edge) < 6 * BIN
    error = np.convolve(line - db(truth), np.ones(33) / 33, 'same')
    ok = ~np.convolve(unsure, np.ones(33), 'same').astype(bool)
    ok[:20] = ok[-20:] = False
    worst = np.abs(error[ok]).max()
    assert worst < tolerance, (name, worst, hz[ok][np.abs(error[ok]).argmax()] / 1e6)
    return f'{name}: within {worst:.2f} dB of the truth, signals and gaps'


def comes_and_goes(rate, start, stop):
    """A transmitter that is on during passes 20-23, once in a clear place and once in the notch."""
    span = rate // 8 * 7
    clear, notch = start * 1e6 + 0.25 * span, start * 1e6 + 1.5 * span - 1e6
    lines, _ = sweep(Air(rate, [(clear, -30, 20, 23), (notch, -30, 20, 23)]), start, stop, 30)
    seen = lambda hz: [p for p in range(8, 30) if lines[p][int(hz_to_bin(hz, start)) + np.arange(-1, 3)].max() > -80]
    assert seen(clear) == [20, 21, 22, 23], seen(clear)
    assert seen(notch) in ([20, 21, 22, 23, 24], [21, 22, 23, 24], [21, 22, 23]), seen(notch)
    # Peak-hold: one burst in a held-back pass must appear in the next message, once.
    lines, _ = sweep(Air(rate, [(clear, -30, 20, 20)]), start, stop, 30, hold=lambda p: p % 2 == 0)
    seen = [p for p in range(8, 30) if np.nanmax(np.append(lines[p][int(hz_to_bin(clear, start)) + np.arange(-1, 3)], -200)) > -80]
    assert seen == [21], seen
    return 'on and off in the right passes (in the notch: one pass late), a burst in a combined pass is kept'


race = [(5658e6 + 37e6 * i, 20e6, -80) for i in range(8)]
jobs = {}
for rate in (40_000_000, 80_000_000):
    M, span = f'{rate // 10**6} MS/s', rate / 8 * 7
    jobs[f'{M} empty 5600-6000'] = lambda r=rate: empty_band(r, 5600, 6000, 40)
    jobs[f'{M} empty 5080-6185'] = lambda r=rate: empty_band(r, 5080, 6185, 16)
    jobs[f'{M} tones'] = lambda r=rate: tones(r, 5600, 6000, 24)
    jobs[f'{M} bursts'] = lambda r=rate: comes_and_goes(r, 5600, 6000)
    jobs[f'{M} video'] = lambda r=rate, s=span: bands(r, 'one 20 MHz signal across a step edge', 5600, 6000, 30, [(5600e6 + 2 * s, 20e6, -75)], 1.0)
    jobs[f'{M} race'] = lambda r=rate: bands(r, 'all eight Raceband channels', 5600, 6000, 40, race, 1.2)
    jobs[f'{M} two steps'] = lambda r=rate, s=span: bands(r, 'steady signal in a two-step range', 5600, 5600 + int(2 * s / 1e6), 60, [(5600e6 + s * 0.3, 20e6, -75)], 1.2)
    # Every step holds a signal at the same place: no way to tell it from the filter, so nothing may
    # be learned and the picture stays within the filter's own sag.
    jobs[f'{M} same place'] = lambda r=rate, s=span: bands(r, 'a signal at the same place in every step', 5600, 5880, 40,
                                                          [(5600e6 + s * (i + 0.5), 15e6, -75) for i in range(int(280e6 / s))], 6.6)
with ThreadPoolExecutor(4) as pool:
    running = {name: pool.submit(job) for name, job in jobs.items()}
    failed = 0
    for name, job in running.items():
        try:
            print(f'{name:28} {job.result()}')
        except AssertionError as e:
            failed += 1
            print(f'{name:28} FAILED {e}')
sys.exit(1 if failed else 0)
