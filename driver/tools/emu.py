"""python emu.py PATH/TO/iq_stream.S
Emulates iq_stream.S with modelled ICAP producer, SPI bridge and USB DMA.
Checks packets for wire order, step tags, contiguity and ring overwrite."""
import sys, re
from pathlib import Path
import nds32asm as A
SRC = Path(sys.argv[1] if len(sys.argv) > 1 else 'firmware/iq_stream.S')
M32 = 0xffffffff
class Emu:
    def __init__(s, rate=80, cycles_us=80, spi_us=2.0, cal_us=60, dma_us=None, base=0):
        code, _ = A.assemble(SRC); lines, s.equ = A.preprocess(SRC.read_text(encoding='utf-8'), {})
        s.code, s.rate, s.cy = code, rate, 1 / cycles_us
        s.spi_us, s.cal_us = spi_us, cal_us; s.dma_us = dma_us or 2048 / rate * 0.8
        s.r = [0] * 32; s.r[31] = 0x2040000; s.pc = 0; s.t = 0.0; s.mem = {}; s.n = 0
        s.dma_done = 0; s.dma_end = None; s.dma_desc = None; s.packets = []; s.on = None
        s.spi_busy = 0; s.spi_ctl = 0; s.rf = {}; s.spi_val = 0; s.lo = 0.0; s.cal_start = None; s.base = base
        s.mem[0x2038360 + 4] = 0x1234; s.retunes = []; s.lengths = 44 << 16 | 1 << 14 | 8196
    def prod(s): return 0 if s.on is None else int((s.t - s.on) * s.rate)
    def load(s, a):
        if a == 0x89020068: return int(s.t) & M32
        if a == 0x800210b4: return s.prod() & 0xffff
        if a == 0x7c004000: return 2 if s.t < s.spi_busy else 0
        if a == 0x7c004010: return s.spi_ctl
        if a == 0x7c004018:
            assert s.t >= s.spi_busy; return s.spi_val
        if a == 0x5400030c:
            if s.dma_end is not None and s.t >= s.dma_end:
                h, pos, sub = s.dma_desc
                s.packets.append(dict(pos=pos, seq=s.mem.get(h + 36, 0), tag=s.mem.get(h + 20, 0), us=s.mem.get(h + 16, 0), t=s.t, stale=s.prod() - pos > 65536, lo=s.lo))
                s.dma_done = s.mem[0x54000308]; s.dma_end = None
            return s.dma_done
        return s.mem.get(a, 0)
    def store(s, a, v):
        s.mem[a] = v
        if a == 0x80021090 and v == 0x24f3: s.on = s.t - s.base / s.rate
        if a == 0x7c004010: s.spi_ctl = v
        if a == 0x7c004014:
            assert s.t >= s.spi_busy, 'SPI launched while busy'
            s.spi_busy = s.t + s.spi_us; reg = s.spi_ctl & 0xfff | (s.spi_ctl & 0xe000)
            if s.spi_ctl & 0x1000:
                s.spi_val = s.rf.get(reg, 0)
                if reg & 0xfff == 0xd7c: s.spi_val = (1 << 21) if s.cal_start is not None and s.t - s.cal_start > s.cal_us else 0
            else:
                s.rf[reg] = v
                if reg & 0xfff == 0xca8: s.lo = s.t; s.retunes.append(v)
                if reg & 0xfff == 0xcc4 and v >> 29 & 1: s.cal_start = s.t
                s.lo = s.t                                  # last RF write
        if a == 0x54000308 and v != s.dma_done:
            i = (v - 1) & 3; d = 0x2040000 + 16 * i; src = s.mem[d + 8]
            assert s.mem[d + 4] == s.lengths and s.mem.get(s.mem[d] + 44) == 0, 'DMA lengths or trailer'
            assert 0xe0200000 <= src < 0xe0240000
            ring = (src - 0xe0200000) // 4; p = s.prod()
            pos = p - ((p - ring) % 65536)                  # newest ring content at that slot
            assert p - pos >= 2048, f'submitted before captured: {p - pos}'
            s.dma_end = s.t + s.dma_us; s.dma_desc = (s.mem[d], pos, s.t)
    def step(s):
        c = s.code; pc = s.pc; s.t += s.cy; s.n += 1
        if c[pc] & 0x80:
            h = c[pc] << 8 | c[pc + 1]; s.pc += 2
            if h >> 8 == 0xdd: s.r[0] = 0; return           # ROM PHY call
            s.r[h >> 6 & 7] = s.r[h >> 3 & 7] & 0xffff; return
        w = int.from_bytes(c[pc:pc + 4], 'big'); op = w >> 25; rt, ra, rb = w >> 20 & 31, w >> 15 & 31, w >> 10 & 31
        r = s.r; i15 = w & 0x7fff; s15 = i15 - (0x8000 if i15 & 0x4000 else 0); s.pc += 4
        sg = lambda v, b: v - (1 << b) if v >> (b - 1) & 1 else v
        if op == 2: r[rt] = s.load((r[ra] + s15 * 4) & M32); s.t += 0.03
        elif op == 0xa: s.store((r[ra] + s15 * 4) & M32, r[rt]); s.t += 0.01
        elif op == 0xe: s.store(r[ra], r[rt]); r[ra] = (r[ra] + s15 * 4) & M32
        elif op == 0x23: r[rt] = (w & 0xfffff) << 12
        elif op == 0x22: r[rt] = sg(w & 0xfffff, 20) & M32
        elif op == 0x28: r[rt] = (r[ra] + s15) & M32
        elif op == 0x2a: r[rt] = r[ra] & i15
        elif op == 0x2b: r[rt] = r[ra] ^ i15
        elif op == 0x2c: r[rt] = r[ra] | i15
        elif op == 0x2e: r[rt] = int(r[ra] < (s15 & M32))
        elif op == 0x33: r[rt] = r[ra] & ~i15 & M32
        elif op == 0x20:
            f = w & 31; a, b = r[ra], r[rb]
            r[rt] = {0: a + b, 1: a - b, 6: int(a < b), 7: int(sg(a, 32) < sg(b, 32)), 2: a & b, 3: a ^ b, 4: a | b, 5: ~(a | b), 0x12: a & ~b, 8: a << rb, 9: a >> rb}[f] & M32
        elif op == 0x21: r[rt] = r[ra] & ~(1 << rb) & M32
        elif op == 0x24:
            if w >> 24 & 1: r[30] = s.pc
            s.pc = pc + 2 * sg(w & 0xffffff, 24)
        elif op == 0x26:
            if (r[rt] == r[ra]) != bool(w >> 14 & 1): s.pc = pc + 2 * sg(w & 0x3fff, 14)
        elif op == 0x27:
            if (r[rt] == 0) == ((w >> 16 & 15) == 2): s.pc = pc + 2 * sg(w & 0xffff, 16)
        elif op == 0x25: s.pc = r[30]
        elif op == 0x32: pass
        else: raise SystemExit(f'opcode {op:#x} at {pc:#x}')
    def run(s, us):
        end = s.t + us
        while s.t < end:
            s.step()
            if s.mem.get(0x2038360 + 28, 0) not in (0, 1): return s.mem[0x2038360 + 28]
        return 1
C = 0x2041000; MB = 0x2038360
def script(e, i):
    P = 1 << 13; ops = [(2,0x240,0,0xf0000000),(2,0x204,0xc00000,0xc00000),(2,0x21c,0x60000,0x60000),(1,0xcf8,0x90,0),(1,0xca8,0x80000000|i,0),(1,0xcac,5,0),(2,0xcb8,0xffff0,0x5050),(2,0xd20,4,0),(2,0xcc4,0,1<<30),(1,0xce0,0x42956473,0),(2,0xcc8,0,1),(2,0xcc4,0,1<<29),(3,0xd7c,1<<21,1<<21),(2,0xcc4,1<<29,0),(2,0xcc4,1<<30,0),(4,0xc0c,P|0xd78,0),(2,0xcc4,3<<29,0),(2,0xcc8,1,0),(2,0xd20,0,4),(1,0xce0,0,0),(2,0x240,0xf0000000,0),(0,0,0,0)]
    for k, (o, a, x, y) in enumerate(ops):
        for j, v in enumerate((o << 24 | P | a if o else 0, x, y)): e.mem[C + 0x200 + 512 * i + 12 * k + 4 * j] = v
def start(e, n, K, settle):
    e.mem[C + 64] = 5; e.mem[C + 48] = n; k = len(e.packets); assert e.run(3000) == 1 and len(e.packets) - k <= 2, "hold"
    for i in range(n): script(e, i)
    for k, v in ((52, K * 2048), (56, settle), (64, 4)): e.mem[C + k] = v
def check(e, a, b, n, K, label):
    p = e.packets[a:b]; tagged = [x for x in p if x['tag'] >> 31]
    seqs = [x['seq'] for x in p]; assert seqs == list(range(seqs[0], seqs[0] + len(p))), 'wire sequence'
    assert not any(x['stale'] for x in p), 'ring overwritten'
    steps = [tagged[i:i + K] for i in range(0, len(tagged) // K * K, K)]
    for i, st in enumerate(steps):
        assert len({x['tag'] & 0xffff for x in st}) == 1 and all(st[j + 1]['pos'] - st[j]['pos'] == 2048 for j in range(K - 1)), ('dwell', i)
        if i: assert st[0]['tag'] & 0xffff == ((steps[i - 1][0]['tag'] & 0xffff) + 1) % n, 'step order'
    if len(steps) > 3:
        per = (steps[-1][0]['t'] - steps[1][0]['t']) / (len(steps) - 2)
        print(f'{label}: {len(steps)} steps, {per:.1f} us/step, script {steps[-1][0]["us"]} us, bad status {sum(x["tag"] >> 16 & 0x7fff for x in tagged)}')
    return steps
if __name__ == '__main__':
    for kw in (dict(rate=40), dict(rate=80), dict(rate=80, spi_us=8, cal_us=150), dict(rate=80, dma_us=25), dict(rate=80, base=2**32 - 2048 * 60)):
        e = Emu(**kw); base = e.base
        assert e.run(200) == 1 and e.mem[MB] == 0x41495242
        e.mem[MB + 60] = 1; assert e.run(1000) == 1; plain = len(e.packets)
        n, K, settle = 5, 6, 8000
        start(e, n, K, settle); s = e.run(9000); assert s == 1, ('state', s)
        k = len(e.packets); st = check(e, plain - 1, k, n, K, str(kw))
        for q in range(3):                                   # stop at awkward moments, retune by doorbell, restart
            e.run(137 * (q + 1)); e.mem[C + 48] = 0; s = e.run(1500); assert s == 1, ('after stop', s)
            assert e.packets[-1]['tag'] == 0 and e.mem[C + 8] == e.mem[C + 12]
            start(e, n, K, settle); s = e.run(5000); assert s == 1, ('restart', s)
        for q in range(3):                                   # pause, retune by doorbell, go on: plain samples, none in between
            e.mem[C + 48] = 0; e.run(1500); usual = e.dma_us; e.dma_us = 1800 if q else usual   # a packet stuck behind control transfers
            e.run(60); e.mem[C + 64] = 5; e.mem[C + 48] = 1; e.run(100); k = len(e.packets)
            script(e, 0); e.mem[C + 4] = C + 0x200; e.mem[C + 8] += 1; s = e.run(2500 + 333 * q); assert s == 1, ('paused', s)
            assert e.mem[C + 8] == e.mem[C + 12] and len(e.packets) - k <= 1, 'retune while paused'; e.dma_us = usual
            e.mem[C + 48] = 0; s = e.run(1500); assert s == 1 and len(e.packets) > k + 5, ('resumed', s)
            p = e.packets[k + 1:]; assert not any(x['tag'] or x['stale'] for x in p) and all(y['seq'] == x['seq'] + 1 and y['pos'] - x['pos'] == 2048 for x, y in zip(p, p[1:])), 'plain after pause'
        e.mem[MB + 36] = 1; s = e.run(3000); assert s == 3 and e.mem[MB + 40] == e.mem[MB + 44] == len(e.packets), (s, e.mem[MB + 40], e.mem[MB + 44], len(e.packets))
        for w in range(12):                                  # stop anywhere inside a step; the RF script must still finish
            e = Emu(**kw); e.run(200); e.mem[MB + 60] = 1; e.run(400); start(e, n, K, settle); e.run(300 + 41 * w); e.mem[C + 48] = 0 if w % 2 else n
            e.mem[MB + 36] = 1; s = e.run(3000); assert s == 3, s
            for _ in range(60000): e.step()
            assert e.mem[C + 8] == e.mem[C + 12] and e.rf[1 << 13 | 0x240] == 0 and e.rf[1 << 13 | 0xce0] == 0, 'script left unfinished'
        e = Emu(**kw); e.mem[MB + 32] = 60; e.run(200); e.mem[MB + 60] = 1; e.run(400); start(e, n, K, settle)
        s = e.run(20000); assert s == 2 and len(e.packets) == 60, ('finite', s, len(e.packets))
    if 'report_result:' in SRC.read_text(encoding='utf-8'):       # experiments: other DMA lengths, calibration result per step
        e = Emu(rate=80); e.run(200); e.lengths = e.mem[C + 112] = 48 << 16 | 1 << 14 | 8192; e.rf[1 << 13 | 0xd74] = 0x1234abcd; e.mem[MB + 60] = 1; e.run(1000)
        e.mem[C + 64] = 5; e.mem[C + 48] = 5; e.run(500)
        for i in range(5):
            script(e, i); k = next(k for k in range(40) if e.mem[C + 0x200 + 512 * i + 12 * k] >> 24 == 4) + 1; a = C + 0x200 + 512 * i
            for j in range(3 * 41 - 1, 3 * k + 2, -1): e.mem[a + 4 * j] = e.mem.get(a + 4 * (j - 3), 0)
            e.mem[a + 12 * k] = 5 << 24 | 1 << 13 | 0xd74
        for k, v in ((52, 6 * 2048), (56, 8000), (64, 4)): e.mem[C + k] = v
        k = len(e.packets); s = e.run(9000); assert s == 1, s; t = [p for p in e.packets[k:] if p['tag'] >> 31]
        assert len(t) > 20 and all(p['us'] >> 16 == 0x1234 and 50 < (p['us'] & 0xffff) < 900 and not p['tag'] >> 16 & 0x7fff for p in t), 'calibration report'
        print('experiments:', len(t), 'packets, script', t[-1]['us'] & 0xffff, 'us')
    print('all emulator checks passed')
