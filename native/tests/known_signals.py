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
SPAN = {40_000_000: 35_000_000, 80_000_000: 45_000_000}      # the part of each step that is used, as in main.rs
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
        if rate == 80_000_000:                     # its 60 MHz setting: 3 dB less at 20 MHz, 6 dB at 25 (measured)
            self.gain *= 10 ** (-3 * (np.abs(f) / 20e6) ** 3.1 / 20)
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


def run(header, steps, data):
    out = subprocess.run([exe, '--dsp'], input=json.dumps({**header, 'steps': steps}).encode() + b'\n' + b''.join(data),
                         stdout=subprocess.PIPE, check=True).stdout
    messages, at = [], 0
    while at < len(out):
        size = struct.unpack_from('<I', out, at)[0]
        messages.append(out[at + 4:at + 4 + size])
        at += 4 + size
    return messages


def sweep(air, start, stop, passes, hold=lambda p: False, FFT=FFT):
    """Run the bridge's processing; returns the stitched dB line of every pass."""
    rate, span = air.rate, SPAN[air.rate]
    BIN = 20e6 / FFT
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
    header = {'rate': rate, 'span': span, 'dc_offset': 2e6, 'flat_steps': 24, 'fft': FFT, 'learn': count >= 5}
    lines = np.full((passes, count * keep), np.nan)
    for k, message in enumerate(run(header, steps, data)):
        if message:
            first = struct.unpack_from('<Q', message)[0]
            position = (first - start * 1e6) / BIN
            assert position == int(position) == k % count * keep, 'step in the wrong place'
            lines[k // count, int(position):int(position) + keep] = np.frombuffer(message, '<f4', -1, 8)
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
    span, on = SPAN[rate], lambda hz: start * 1e6 + round((hz - start * 1e6) / BIN) * BIN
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
    span = SPAN[rate]
    clear, notch = start * 1e6 + 0.25 * span, start * 1e6 + 1.5 * span - 1e6
    lines, _ = sweep(Air(rate, [(clear, -30, 20, 23), (notch, -30, 20, 23)]), start, stop, 30)
    seen = lambda hz: [p for p in range(8, 30) if lines[p][int(hz_to_bin(hz, start)) + np.arange(-1, 3)].max() > -80]
    assert seen(clear) == [20, 21, 22, 23], seen(clear)
    level = lines[20:24, int(hz_to_bin(clear, start)) + np.arange(-1, 3)].max(axis=1)
    assert np.abs(level - (-30 - 6.02 + OFFSET)).max() < 1.8, level     # up to 1.4 between two bins
    assert seen(notch) in ([20, 21, 22, 23, 24], [21, 22, 23, 24], [21, 22, 23]), seen(notch)
    # Peak-hold: one burst in a held-back pass must appear in the next message, once.
    lines, _ = sweep(Air(rate, [(clear, -30, 20, 20)]), start, stop, 30, hold=lambda p: p % 2 == 0)
    seen = [p for p in range(8, 30) if np.nanmax(np.append(lines[p][int(hz_to_bin(clear, start)) + np.arange(-1, 3)], -200)) > -80]
    assert seen == [21], seen
    return 'on and off in the right passes (in the notch: one pass late), a burst in a combined pass is kept'


def combined(rate, start, stop):
    """Every second pass held back: the floor must stay even, without a dent at the notch."""
    lines, keep = sweep(Air(rate), start, stop, 121, hold=lambda p: p % 2 == 1)
    line = smooth(mean(lines[40::2]), 33)
    dent = np.abs(line - np.median(line)).max()
    assert dent < 0.8, dent
    return f'two sweeps combined: floor even within {dent:.2f} dB'


def one_fft(rate):
    """The finest bins the page can ask for, with the fewest spectra to average."""
    lines, _ = sweep(Air(rate), 5080, 6185, 30, FFT=4096)
    line = smooth(mean(lines[10:]), 257)
    error = np.abs(line - np.median(line)).max()
    assert error < 0.8, error
    return f'floor with fft 4096 even within {error:.2f} dB'


def few_steps(rate):
    """Weak signals at the same place in each of three steps must not be learned as filter shape."""
    span = SPAN[rate]
    level = floor_level(rate) + 4
    signals = [(5650e6 + span * (i + 0.5), 15e6, level) for i in range(3)]
    lines, keep = sweep(Air(rate, bands=signals), 5650, 5650 + int(3 * span / 1e6), 40)
    line = smooth(mean(lines[20:]))
    contrast = min(line[i * keep + keep // 2 + 60] - line[i * keep + keep // 8] for i in range(3))
    assert contrast > 4.5, contrast
    return f'weak signals at the same place in 3 steps still stand out by {contrast:.1f} dB'


def short_bursts(rate):
    """A short burst at every possible moment of a capture, in the narrow view and in the sweep."""
    n = FFT * rate // 20_000_000
    result = []
    for kind, micros, allowed in (('watch', 10, 8), ('watch', 24, 5.5), ('sweep', 24, 4)):
        length, steps, data = int(micros * rate / 1e6), [], []
        for at in np.linspace(n, 3 * n, 60).astype(int):
            x = np.zeros(CAPTURE, complex)
            x[at:at + length] = 3000 * np.exp(2j * np.pi * 256.5 / n * np.arange(length))
            data.append(np.stack([x.real, x.imag], 1).astype(np.int16).tobytes())
            steps.append({'kind': kind, 'samples': CAPTURE, 'centre': 5.8e9, 'side': 0, 'detector': 'peak'})
        header = {'rate': rate, 'span': SPAN[rate], 'dc_offset': 0, 'flat_steps': 0, 'fft': FFT}
        peaks = [np.frombuffer(m, '<f4', -1, 8).max() for m in run(header, steps, data)]
        spread = max(peaks) - min(peaks)
        assert spread < allowed, (kind, micros, spread)
        result.append(f'{micros} us {kind} {spread:.1f} dB')
    return 'burst level depends on its moment by at most ' + ', '.join(result)


def live(rate):
    """Live view: steady tones at and near the centre, and where the notches are."""
    worst = 0
    for hz in (0, 1200, -1200, 40e3, 2e6, -2e6, 8e6, -15e6):
        air = Air(rate, [(5.8e9 + hz, -20, 0, 1e9)])
        steps, data = [], []
        for i in range(12):
            side = 1 if i % 2 else -1
            data.append(air.capture(5.8e9 + side * 2e6, i).tobytes())
            steps.append({'kind': 'live', 'samples': CAPTURE, 'centre': 5.8e9, 'side': side})
        header = {'rate': rate, 'span': SPAN[rate], 'dc_offset': 2e6, 'flat_steps': 0, 'fft': FFT}
        levels = []
        for m in run(header, steps, data)[1:]:
            x = np.frombuffer(m, '<i2').astype(float).reshape(-1, 2) @ [1, 1j]
            t = np.arange(len(x)) / 40e6
            w = np.hanning(len(x))
            got = 20 * np.log10(np.abs(np.sum(x * w * np.exp(-2j * np.pi * hz * t))) / w.sum() / 8192)
            levels.append(got)
        # The live view is not corrected: the filter takes what it takes 2 MHz further out or in.
        at = np.abs(hz) + np.array([-2e6, 2e6])
        loss = 20 * np.log10(np.interp(at, np.fft.fftshift(air.f), np.fft.fftshift(air.gain)).clip(1e-9))
        lowest, highest = -20 + min(loss[1], 0), -20 + (loss[0] if at[0] > 3e5 else 0)
        assert lowest - 1.3 < min(levels) and max(levels) < highest + 1.3, (hz, levels, lowest, highest)
        worst = max(worst, max(levels) - min(levels))
    assert worst < 1.2, worst
    return f'steady tones keep their level within {worst:.1f} dB from snapshot to snapshot'


def narrow(rate):
    """A range of 30 MHz in one tuning: a packet as wide as HDZero's (23.4 MHz) shows in full in the
    rows in which it is on, and tones show once, also where a tuning has its notch."""
    centre, start, shift, size = 5.8e9, 5785e6, round(1e6 / BIN) * BIN, 4 * CAPTURE
    keep = int(SPAN[rate] / BIN) // 2 * 2
    header = {'rate': rate, 'span': SPAN[rate], 'dc_offset': 2e6, 'flat_steps': 0, 'fft': FFT}
    def rows(air_at, turns=4, per_turn=6):
        steps, data = [], []
        for i in range(turns * per_turn):
            side = 1 if i // per_turn % 2 else -1
            data += [air_at(i).capture(centre + side * shift, i).tobytes() for _ in range(size // CAPTURE)]
            steps.append({'kind': 'watch', 'samples': size, 'centre': centre, 'side': side, 'turn': i % per_turn == 0, 'detector': 'mean'})
        out = run(header, steps, data)
        firsts = {struct.unpack_from('<Q', m)[0] for m in out}
        assert firsts == {round(centre - keep // 2 * BIN)}, firsts
        return np.array([np.frombuffer(m, '<f4', -1, 8) for m in out]), centre - keep // 2 * BIN
    at = lambda hz, first: int(round((hz - first) / BIN))
    offs = [round(x / BIN) * BIN for x in (-14.5e6, -1e6, 0, 1e6, 9e6)]
    lines, first = rows(lambda i, air=Air(rate, [(centre + o, -40, 0, 1e9) for o in offs]): air)
    rest = np.ones(lines.shape[1], bool)
    for o in offs:
        b = at(centre + o, first)
        got = lines[6:, b]                         # the first turn has nothing to show in its notch
        sag = max(-db(np.interp(o + s * shift, np.fft.fftshift(Air(rate).f), np.fft.fftshift(Air(rate).gain)) ** 2 + 1e-9) for s in (-1, 1) if abs(o + s * shift) > 4e5)
        assert (got > -46.02 + OFFSET - sag - 0.5).all() and (got < -46.02 + OFFSET + 0.5).all(), (o, got.min(), got.max(), sag)
        rest[max(0, b - 60):b + 61] = False
    extra = lines[6:, rest].max() - floor_level(rate)
    assert extra < 4, extra
    # Irregular packets, so that those of one turn don't line up with those of the turn before. The
    # signal has a real dip at the channel's centre, which must show in every packet.
    quiet = Air(rate)
    packet = Air(rate, bands=[(centre - 5.95e6, 11.5e6, -80), (centre + 5.95e6, 11.5e6, -80)])
    on = np.random.default_rng(5).random(400) < 0.35
    lines, first = rows(lambda i: packet if on[i] else quiet, per_turn=20)
    inside = slice(at(centre - 11e6, first), at(centre + 11e6, first))
    for i in range(20, len(lines)):
        loud = lines[i] > (floor_level(rate) - 80) / 2
        dip = slice(at(centre - 0.1e6, first), at(centre + 0.1e6, first) + 1)
        assert not loud[dip].any(), (i, 'the dip is filled')
        share = loud[inside].mean()
        assert share > 0.96 if on[i] else share < 0.02, (i, share)   # the dip is 1.8%
    return '30 MHz range: 23.4 MHz packets show whole, with their dip at the centre, and only while they are on, tones once and also in the notch'


race = [(5658e6 + 37e6 * i, 20e6, -80) for i in range(8)]
jobs = {}
for rate in (40_000_000, 80_000_000):
    M, span = f'{rate // 10**6} MS/s', SPAN[rate]
    jobs[f'{M} empty 5600-6000'] = lambda r=rate: empty_band(r, 5600, 6000, 40)
    jobs[f'{M} empty 5080-6185'] = lambda r=rate: empty_band(r, 5080, 6185, 16)
    jobs[f'{M} tones'] = lambda r=rate: tones(r, 5600, 6000, 24)
    jobs[f'{M} bursts'] = lambda r=rate: comes_and_goes(r, 5600, 6000)
    jobs[f'{M} video'] = lambda r=rate, s=span: bands(r, 'one 20 MHz signal across a step edge', 5600, 6000, 30, [(5600e6 + 2 * s, 20e6, -75)], 1.0)
    jobs[f'{M} race'] = lambda r=rate: bands(r, 'all eight Raceband channels', 5600, 6000, 40, race, 1.2)
    # Too few steps to learn from: the bridge calibrates on the whole band first, which --dsp doesn't.
    jobs[f'{M} two steps'] = lambda r=rate, s=span: bands(r, 'steady signal in a two-step range', 5600, 5600 + int(2 * s / 1e6), 60, [(5600e6 + s * 0.3, 20e6, -75)], 7)
    jobs[f'{M} three steps'] = lambda r=rate: few_steps(r)
    jobs[f'{M} combined'] = lambda r=rate: combined(r, 5600, 6000)
    jobs[f'{M} finest bins'] = lambda r=rate: one_fft(r)
    jobs[f'{M} short bursts'] = lambda r=rate: short_bursts(r)
    jobs[f'{M} narrow view'] = lambda r=rate: narrow(r)
    jobs[f'{M} live view'] = lambda r=rate: live(r)
    # Every step holds a signal at the same place: no way to tell it from the filter, so nothing may
    # be learned and the picture stays within the filter's own sag.
    jobs[f'{M} same place'] = lambda r=rate, s=span: bands(r, 'a signal at the same place in every step', 5600, 5880, 40,
                                                          [(5600e6 + s * (i + 0.5), 15e6, -75) for i in range(int(280e6 / s))], 7)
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
