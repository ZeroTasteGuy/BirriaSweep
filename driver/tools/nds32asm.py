"""Minimal NDS32 assembler for firmware/iq_stream.S (the subset it uses, no relaxation).
`python nds32asm.py SOURCE HEADER --check` must reproduce the shipped image before any use."""
import argparse, hashlib, re, struct, sys
from pathlib import Path
REG = {**{f'r{i}': i for i in range(32)}, 'fp': 28, 'gp': 29, 'lp': 30, 'sp': 31}
ALU1 = {'add': 0, 'sub': 1, 'slt': 6, 'slts': 7, 'and': 2, 'xor': 3, 'or': 4, 'nor': 5, 'bitc': 0x12}
SHI = {'slli': 8, 'srli': 9, 'srai': 10}
IMM = {'addi': (0x28, 1), 'andi': (0x2a, 0), 'xori': (0x2b, 0), 'ori': (0x2c, 0), 'slti': (0x2e, 1), 'bitci': (0x33, 0)}
MEM = {'lwi': 0x02, 'swi': 0x0a, 'lwi.bi': 0x06, 'swi.bi': 0x0e}

def checksum(data):
    s = 0
    for w, in struct.iter_unpack('<I', data):
        s = (s >> 1) ^ (((s & 0x10921111).bit_count() & 1) << 31) ^ w
    return s

def preprocess(text, defines):
    text = re.sub(r'/\*.*?\*/', ' ', text, flags=re.S)
    equ, macros, out = dict(defines), {}, []
    def run(lines):
        i, stack = 0, []
        while i < len(lines):
            line = lines[i].strip(); i += 1
            if not line: continue
            w = line.split(None, 1); op = w[0]; arg = w[1] if len(w) > 1 else ''
            if op in ('.ifdef', '.ifndef'): stack.append((arg.strip() in equ) == (op == '.ifdef')); continue
            if op == '.else': stack[-1] = not stack[-1]; continue
            if op == '.endif': stack.pop(); continue
            if not all(stack):
                continue
            if op == '.macro':
                p = arg.replace(',', ' ').split(); body = []
                while lines[i].strip() != '.endm': body.append(lines[i]); i += 1
                i += 1; macros[p[0]] = (p[1:], body); continue
            if op in ('.equ', '.set'):
                k, v = arg.split(',', 1); equ[k.strip()] = ev(v, equ); continue
            if op in macros:
                params, body = macros[op]; vals = [a.strip() for a in arg.split(',')] if arg else []
                b = '\n'.join(body)
                for p, v in zip(params, vals): b = re.sub(r'\\' + p + r'\b', lambda _: v, b)
                run(b.split('\n')); continue
            if op.startswith('.'): continue
            out.append(line)
    run(text.split('\n'))
    return out, equ

def ev(e, names):
    return int(eval(re.sub(r'/', '//', e), {'__builtins__': {}}, names))

def assemble(path, base=0x915000):
    lines, equ = preprocess(Path(path).read_text(encoding='utf-8'), {})
    items, pc, labels = [], 0, []
    for l in lines:
        m = re.match(r'^(\w+):\s*(.*)$', l)
        if m: labels.append((m[1], pc)); l = m[2]
        if not l: continue
        size = 2 if l.split()[0] in ('jral5', 'zeh33') else 4
        items.append((pc, l)); pc += size
    def target(t, at):
        m = re.match(r'^(\d+)([bf])$', t)
        if not m:
            hit = [p for n, p in labels if n == t]
            if len(hit) != 1: raise SystemExit(f'label {t}: {hit}')
            return hit[0]
        c = [p for n, p in labels if n == m[1] and (p > at if m[2] == 'f' else p <= at)]
        return min(c) if m[2] == 'f' else max(c)
    code, listing = b'', []
    for at, l in items:
        op, _, rest = l.partition(' ')
        a = [x.strip() for x in re.split(r',(?![^\[]*\])', rest)] if rest.strip() else []
        r = lambda s: REG[s.lstrip('$')]
        def imm(s, bits, signed):
            v = ev(s, equ); lo, hi = (-(1 << bits - 1), (1 << bits - 1) - 1) if signed else (0, (1 << bits) - 1)
            if not lo <= v <= hi: raise SystemExit(f'immediate out of range: {l}')
            return v & ((1 << bits) - 1)
        def rel(s, bits):
            d = target(s, at) - at; assert d % 2 == 0; d //= 2
            if not -(1 << bits - 1) <= d < 1 << bits - 1: raise SystemExit(f'branch too far: {l}')
            return d & ((1 << bits) - 1)
        if op == 'jral5': w = 0xdd20 | r(a[0])
        elif op == 'sethi': w = 0x23 << 25 | r(a[0]) << 20 | imm(a[1], 20, 0)
        elif op == 'movi': w = 0x22 << 25 | r(a[0]) << 20 | imm(a[1], 20, 1)
        elif op in IMM: c, s = IMM[op]; w = c << 25 | r(a[0]) << 20 | r(a[1]) << 15 | imm(a[2], 15, s)
        elif op in ALU1: w = 0x20 << 25 | r(a[0]) << 20 | r(a[1]) << 15 | r(a[2]) << 10 | ALU1[op]
        elif op in SHI: w = 0x20 << 25 | r(a[0]) << 20 | r(a[1]) << 15 | imm(a[2], 5, 0) << 10 | SHI[op]
        elif op == 'zeh33': w = 0x9601 | r(a[0]) << 6 | r(a[1]) << 3
        elif op == 'bclr': w = 0x21 << 25 | r(a[0]) << 20 | r(a[1]) << 15 | imm(a[2], 5, 0) << 10 | 9
        elif op in MEM:
            if op.endswith('.bi'): ra, off = a[1].strip('[]'), a[2]
            else:
                m = re.match(r'^\[(\$\w+)\s*(?:([+-])\s*(.+))?\]$', a[1]); ra = m[1]
                off = f'{m[2]}({m[3]})' if m[2] else '0'
            v = ev(off, equ); assert v % 4 == 0; v //= 4; assert -16384 <= v < 16384
            w = MEM[op] << 25 | r(a[0]) << 20 | r(ra) << 15 | (v & 0x7fff)
        elif op in ('j', 'jal'): w = 0x24 << 25 | (op == 'jal') << 24 | rel(a[0], 24)
        elif op in ('beq', 'bne'): w = 0x26 << 25 | r(a[0]) << 20 | r(a[1]) << 15 | (op == 'bne') << 14 | rel(a[2], 14)
        elif op in ('beqz', 'bnez'): w = 0x27 << 25 | r(a[0]) << 20 | (2 if op == 'beqz' else 3) << 16 | rel(a[1], 16)
        elif op == 'dsb': w = 0x64000008
        elif op == 'mfsr' and a[1] == '$psw': w = 0x64000002 | r(a[0]) << 20 | 0x80 << 10
        elif op == 'ret': w = 0x4a000000 | 30 << 10 | 0x20
        else: raise SystemExit(f'unknown instruction: {l}')
        b = struct.pack('>H' if op in ('jral5', 'zeh33') else '>I', w)
        code += b; listing.append((at, b, l))
    return code, listing

def image(code):
    if not code or len(code) > 4096: raise SystemExit('size')
    im = code + bytes(-len(code) % 16) + bytes(16)
    im = im[:-4] + struct.pack('<I', checksum(im)); assert checksum(im) == 0
    return im

def header(im):
    h = ('/* SPDX-License-Identifier: MIT\n * Copyright (c) 2026 Luigi C.\n * Generated from firmware/iq_stream.S by tools/rebuild_firmware.py.\n'
         f' * SHA256: {hashlib.sha256(im).hexdigest()}\n */\n#ifndef MT7921_IMAGE_H\n#define MT7921_IMAGE_H\n#include <stdint.h>\nstatic const uint8_t mt7921_image[] = {{\n')
    return h + '\n'.join('    ' + ', '.join(f'0x{x:02x}' for x in im[i:i + 16]) + ',' for i in range(0, len(im), 16)) + '\n};\n#endif\n'

if __name__ == '__main__':
    p = argparse.ArgumentParser(); p.add_argument('source'); p.add_argument('header'); p.add_argument('--check', action='store_true')
    a = p.parse_args(); code, listing = assemble(a.source); im = image(code)
    if a.check:
        txt = Path(a.header).read_text(); ref = bytes(int(x, 16) for x in re.findall(r'0x([0-9a-f]{2}),', txt))
        print(len(code), 'code bytes;', len(im), 'vs shipped', len(ref)); bad = 0
        for at, b, l in listing:
            if ref[at:at + len(b)] != b:
                print(f'{at:#x}: ours {b.hex()} ref {ref[at:at+4].hex()}  {l}'); bad += 1
                if bad > 12: break
        print('IDENTICAL' if im == ref else 'DIFFERENT'); sys.exit(im != ref)
    Path(a.header).write_text(header(im), newline='\n'); print(len(code), 'code bytes written')
