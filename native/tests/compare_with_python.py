"""Feeds the same samples to bridge/birria_bridge.py and to the native bridge and compares every
message byte for byte in meaning: same frequency, same length, and how far the values differ.

Run from anywhere:  python native/tests/compare_with_python.py [path of birria-bridge]
"""
import json, struct, subprocess, sys, time
from pathlib import Path

import numpy as np

root = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(root / 'bridge'))
import birria_bridge as bb

exe = sys.argv[1] if len(sys.argv) > 1 else str(root / 'native/target/release/birria-bridge')
rng = np.random.default_rng(1)


class Sink:
    open = True
    def __init__(self): self.messages = []
    def send_binary(self, b): self.messages.append(bytes(b))
    def send_text(self, s): raise RuntimeError(s)


class Replay:
    """Stands in for the stick: hands out prepared captures."""
    def __init__(self): self.queue = []
    def tune(self, hz): pass
    def samples(self): return 0
    def take(self, size, after=0): return self.queue.pop(0)


def capture(n, rate, tuned):
    """Noise with sagging edges, the DC notch, a weak and a strong tone."""
    f = np.fft.fftfreq(n)
    noise = np.fft.fft(rng.standard_normal(n) + 1j * rng.standard_normal(n)) * 10 ** (-20 * f * f / 20)
    noise[np.abs(f) * rate < 250e3] = 0
    x = 20 * np.fft.ifft(noise)
    for hz, level in ((5.695e9, 100), (5.806e9, 3000)):
        if 250e3 < abs(hz - tuned) < rate / 2:
            x += level * np.exp(2j * np.pi * (hz - tuned) / rate * np.arange(n))
    return np.stack([x.real, x.imag], 1).astype(np.int16)


def native(header, captures):
    data = json.dumps(header).encode() + b'\n' + b''.join(c.tobytes() for c in captures)
    out = subprocess.run([exe, '--dsp'], input=data, stdout=subprocess.PIPE, check=True).stdout
    messages = []
    while out:
        n = struct.unpack_from('<I', out)[0]
        messages.append(out[4:4 + n])
        out = out[4 + n:]
    return messages


def compare(name, ours, theirs, kind, skip, limit):
    assert len(ours) == len(theirs), (name, len(ours), len(theirs))
    worst, level, typical = 0.0, 0.0, []
    for a, b in zip(ours, theirs):
        assert len(a) == len(b) and a[:skip] == b[:skip], name
        x, y = np.frombuffer(a[skip:], kind).astype(float), np.frombuffer(b[skip:], kind)
        d = np.abs(x - y)
        typical.append(np.percentile(d, 99.9))
        if d.max() > worst:
            worst, level = d.max(), y[d.argmax()] - np.median(y)
    print(f'{name:44} {len(ours):4} messages, 99.9% within {max(typical):.5f}, largest difference {worst:.5f} '
          f'(at {level:+.1f} from the median)')
    assert max(typical) <= limit / 4 or skip == 0, name
    assert worst <= limit, name


for rate in (40_000_000, 80_000_000):
    bb.cfg.rate, bb.cfg.span_hz = rate, {40_000_000: 35_000_000, 80_000_000: 45_000_000}[rate]
    bb.cfg.flat_steps = 0   # learned differently on purpose; tests/known_signals.py checks it
    header = {'like_python': True, 'rate': rate, 'span': bb.cfg.span_hz, 'dc_offset': bb.cfg.dc_offset_hz, 'flat_steps': 0}
    for fft in (256, 1024, 1000, 4096):
        sink = Sink()
        session = bb.Session(Replay(), sink)
        plan = bb.SweepPlan.make(fft)
        steps, captures = [], []
        width = plan.keep * plan.bin_hz
        for i in range(12 * 6):                    # six passes
            side = 1 if i // 12 % 2 else -1
            centre = 5.6e9 + (i % 12) * width + plan.keep // 2 * plan.bin_hz
            iq = capture(plan.capture, rate, centre + side * plan.shift * plan.bin_hz)
            session.fft_send(centre, iq, plan, side * plan.shift)
            steps.append({'kind': 'sweep', 'samples': len(iq), 'centre': centre, 'side': side})
            captures.append(iq)
        for detector in ('peak', 'mean'):          # then the narrow view
            bb.cfg.watch_detector = detector
            iq = capture(65536 // plan.fft_size * plan.fft_size, rate, 5.8e9)
            session.watch_send(5.8e9, iq, plan)
            steps.append({'kind': 'watch', 'samples': len(iq), 'centre': 5.8e9, 'detector': detector})
            captures.append(iq)
        ours = native({**header, 'fft': fft, 'steps': steps}, captures)
        compare(f'{rate // 10**6} MS/s, fft {fft}: sweep and narrow view (dB)', ours, sink.messages, '<f4', 8, 0.2)
    # Live view, with a change of centre in the middle.
    stick = Replay()
    session = bb.Session(stick, Sink())
    steps, captures, theirs = [], [], []
    for i, centre in enumerate([5_800_000_000] * 4 + [5_700_000_000] * 3):
        side = -session.live_last[1] if session.live_last and session.live_last[0] == centre else -1
        iq = capture(bb.cfg.capture, rate, centre + side * 2e6)
        stick.queue.append(iq)
        session.center = centre
        theirs.append(session.live_snapshot().tobytes())
        steps.append({'kind': 'live', 'samples': len(iq), 'centre': centre, 'side': side})
        captures.append(iq)
    compare(f'{rate // 10**6} MS/s: live view (sample steps)', native({**header, 'fft': 1024, 'steps': steps}, captures),
            theirs, '<i2', 0, 1)

# Time for one 16384-sample step, Python against native (--bench reports the native figure live).
bb.cfg.rate, bb.cfg.span_hz, bb.cfg.flat_steps = 40_000_000, 35_000_000, 24
session, plan = bb.Session(Replay(), Sink()), bb.SweepPlan.make(1024)
iq = capture(16384, 40_000_000, 5.8e9)
times = []
for _ in range(300):
    t = time.perf_counter()
    session.fft_send(5.8e9, iq, plan, plan.shift)
    times.append(time.perf_counter() - t)
print(f'Python FFT step: median {np.median(times) * 1e3:.3f} ms')
