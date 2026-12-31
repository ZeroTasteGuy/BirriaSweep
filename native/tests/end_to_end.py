"""Runs the native bridge like a page would use it: over its WebSocket, with a fake stick and with
a mock of the C driver, through mode changes, overruns, a page reload and every way of stopping.

Usage:  python end_to_end.py BRIDGE [MOCK_LIB_DIR]     (the mock: tests/mock_birriasdr.c)
"""
import atexit, base64, itertools, json, os, signal, socket, struct, subprocess, sys, tempfile, threading, time
import urllib.error, urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

exe = sys.argv[1]
mock = sys.argv[2] if len(sys.argv) > 2 else None
ports = itertools.count(18076)


class Page:
    def __init__(self, port, origin='http://127.0.0.1:1'):
        self.s = socket.create_connection(('127.0.0.1', port), 5)
        self.s.sendall(f'GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nOrigin: {origin}\r\n'
                       f'Sec-WebSocket-Key: {base64.b64encode(os.urandom(16)).decode()}\r\n\r\n'.encode())
        self.f, self.rates, self.levels = self.s.makefile('rb'), [], []
        self.status = self.f.readline().split()[1]
        while self.f.readline() not in (b'\r\n', b''):
            pass

    def send(self, **command):
        data = json.dumps(command).encode()
        mask = os.urandom(4)
        head = bytes([0x81, 0x80 | len(data)]) if len(data) < 126 else bytes([0x81, 0xFE]) + struct.pack('>H', len(data))
        self.s.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))

    def receive(self):
        b0, n = self.f.read(2)
        if n == 126: n = struct.unpack('>H', self.f.read(2))[0]
        elif n == 127: n = struct.unpack('>Q', self.f.read(8))[0]
        data = self.f.read(n)
        if b0 & 15 != 1:
            return data
        message = json.loads(data)
        if message['type'] not in ('rate', 'level'):
            return message
        (self.rates if message['type'] == 'rate' else self.levels).append(message)
        return self.receive()

    def collect(self, seconds):
        end, out = time.time() + seconds, []
        while time.time() < end:
            out.append(self.receive())
        return out


class Bridge:
    def __init__(self, *args, env=None):
        port = next(ports)
        self.port, self.lines = port, []
        self.p = subprocess.Popen([exe, '--no-browser', '--port', str(port), *args], stdout=subprocess.PIPE,
                                  stderr=subprocess.STDOUT, text=True, env={**os.environ, **(env or {})})
        atexit.register(lambda: self.p.poll() is None and self.p.terminate())   # after a failed test
        self.reader = threading.Thread(target=lambda: self.lines.extend(self.p.stdout), daemon=True)
        self.reader.start()
        for _ in range(100):
            try:
                socket.create_connection(('127.0.0.1', port), 1).close()
                break
            except OSError:
                time.sleep(0.05)
        self.wait_for('bridge running')

    def wait_for(self, text, seconds=5):
        end = time.time() + seconds
        while not any(text in line for line in self.lines):
            assert time.time() < end, (text, self.lines)
            time.sleep(0.02)

    def stop(self, how=lambda b: b.p.send_signal(signal.SIGINT)):
        t = time.time()
        how(self)
        assert self.p.wait(8) == 0, self.lines
        self.reader.join(2)
        output = ''.join(self.lines)
        assert 'stick closed' in output and 'MISUSE' not in output and 'panicked' not in output, output
        assert output.count('mock: open') == output.count('mock: close'), output
        return output, time.time() - t


def check_rows(messages, start, stop, steps, name):
    rows = [m for m in messages if isinstance(m, bytes)]
    assert not [m for m in messages if isinstance(m, dict)], messages[-1]
    firsts = [struct.unpack_from('<Q', r)[0] for r in rows]
    assert set(firsts) == {round(start * 1e6 + i * 35e6) for i in range(steps)}, (name, sorted(set(firsts)))
    assert all(len(r) == 8 + 4 * 1792 for r in rows), name
    return rows


def levels(row): return struct.unpack(f'<{len(row) // 4 - 2}f', row[8:])


def fake_stick(scheduler):
    b = Bridge('--fake', '--scheduler', scheduler)
    page = Page(b.port)
    page.send(cmd='info')
    assert page.receive() == {'type': 'info', 'name': 'BirriaSDR MT7921AU', 'rate': 40_000_000}
    page.send(cmd='gain', lna=2, lpf=4, digital=0)
    page.send(cmd='sweep', startMHz=5600, stopMHz=6000, fftSize=1024)
    messages = page.collect(3)
    rows = check_rows(messages, 5600, 6000, 12, scheduler)
    page.send(cmd='gain', lna=1, lpf=4, digital=0)   # while it sweeps
    check_rows(page.collect(0.5), 5600, 6000, 12, scheduler)
    assert page.rates and abs(page.rates[-1]['sweepsPerSecond'] - (58 if scheduler == 'host' else 101)) < 10, page.rates
    # Two gains, and levels to go with them: the fake stick's LNA step is 8 dB.
    before, after = page.levels[-6], page.levels[-1]
    assert 12 <= len(page.levels) <= 19 and 7 < before['rmsDbfs'] - after['rmsDbfs'] < 9, page.levels
    assert after['clippedFraction'] == 0 and -5 < after['peakDbfs'] < -1, after
    clean = 0
    for r in rows[200:]:
        v = sorted(levels(r))
        clean += v[len(v) // 2] < -92               # LNA 2; one garbage sample block would lift this by 30 dB
    assert clean > 0.98 * len(rows[200:]), (clean, len(rows))
    tone = [r for r in rows[200:] if struct.unpack_from('<Q', r)[0] == 5_810_000_000 - 35_000_000]
    peak = max(range(1792), key=lambda i: levels(tone[-1])[i])
    assert abs(5_775e6 + peak * 19531.25 - 5_806e6) < 40e3, peak
    # The live view, then a narrow range, then an invalid one, then the sweep again.
    page.send(cmd='freq', hz=5_800_000_000)
    page.send(cmd='rx')
    live = [m for m in page.collect(1) if len(m) == 65536]
    assert 30 < len(live) < 62, len(live)
    page.send(cmd='sweep', startMHz=5785, stopMHz=5815, fftSize=1024)
    narrow = page.collect(1)
    assert len([m for m in narrow if len(m) == 8 + 4 * 1792]) > 300
    page.send(cmd='sweep', startMHz=6000, stopMHz=5600)
    page.send(cmd='stop')
    while not isinstance(page.receive(), dict): pass
    page.send(cmd='sweep', startMHz=5600, stopMHz=6000)
    page.receive()
    # A reloaded page takes over; an unknown site is refused.
    other = Page(b.port)
    other.send(cmd='sweep', startMHz=5080, stopMHz=6185, fftSize=1024)
    check_rows(other.collect(1.5), 5080, 6185, 32, 'full range')
    assert Page(b.port, 'https://evil.example').status == b'403'
    quit = urllib.request.Request(f'http://127.0.0.1:{b.port}/quit', b'', {'Origin': 'https://evil.example'})
    try:
        urllib.request.urlopen(quit)
        raise AssertionError('foreign site stopped the bridge')
    except urllib.error.HTTPError:
        pass
    out, took = b.stop(lambda b: urllib.request.urlopen(f'http://127.0.0.1:{b.port}/quit', b'').read())
    print(f'fake stick, {scheduler}: {len(rows) / 3 / 12:.1f} sweeps/s over the WebSocket, {clean} of {len(rows) - 200} '
          f'rows clean, stopped in {took:.2f} s')


def wide(scheduler):
    """80 MS/s: clean rows, and more sweeps than a page can draw are combined."""
    b = Bridge('--fake', '--rate', '80', '--scheduler', scheduler, '--fake-retune-us', '400')
    page = Page(b.port)
    page.send(cmd='sweep', startMHz=5600, stopMHz=6000, fftSize=1024)
    rows = [m for m in page.collect(4) if isinstance(m, bytes)][300:]
    assert {struct.unpack_from('<Q', r)[0] for r in rows} == {5_600_000_000 + 45_000_000 * i for i in range(9)}
    assert all(len(r) == 8 + 4 * 2304 for r in rows)
    clean = sum(sorted(levels(r))[1152] < -100 for r in rows)
    assert clean > 0.98 * len(rows), (clean, len(rows))
    rate = page.rates[-1]
    assert rate['sweepsPerSecond'] > (150 if scheduler == 'stick' else 28), rate  # by PC, every retune costs dropped samples
    assert scheduler != 'stick' or rate['rowsPerSecond'] < 100, rate
    b.stop()
    print(f'80 MS/s, {scheduler}: {rate["sweepsPerSecond"]} sweeps/s sent as {rate["rowsPerSecond"]}, {clean} of {len(rows)} rows clean')


def closed_console():
    b = subprocess.Popen([exe, '--fake', '--no-browser', '--port', '18060'], stdout=subprocess.PIPE)
    b.stdout.readline()
    b.stdout.close()
    page = Page(18060)
    page.send(cmd='sweep', startMHz=5600, stopMHz=6000)
    assert len(page.collect(5)) > 2000
    b.send_signal(signal.SIGINT)
    assert b.wait(5) == 0
    print('closed console: keeps sweeping and stops cleanly')


def overruns():
    """A stream that never lasts: three quick restarts, five tries after rests, then it waits for the page."""
    b = Bridge('--fake', '--fake-overrun-ms', '900', '--reopen-after', '1')
    page = Page(b.port)
    page.send(cmd='sweep', startMHz=5600, stopMHz=6000, fftSize=1024)
    got, errors, begun = 0, [], time.time()
    while not errors or 'goes on by itself' in errors[-1]:
        m = page.receive()
        if isinstance(m, dict): errors.append(m['message'])
        else:
            got += 1
            assert got < 260 or sorted(levels(m))[896] < -90, 'garbage after a restart'
    took = time.time() - begun
    assert 'already restarted 3 times' in errors[0] and [e.split('again in ')[1][0] for e in errors[:-1]] == list('11233'), errors
    assert 'keeps stopping' in errors[-1] and not any('plug' in e for e in errors) and got > 3000 and took > 13, (got, took, errors)
    page.send(cmd='sweep', startMHz=5600, stopMHz=6000, fftSize=1024)
    assert isinstance(page.receive(), bytes)       # asked again, it starts again
    b.stop()
    print(f'overruns: 3 restarts, 5 tries after rests, {got} rows, then the error the page expects')


def stalls(*args, dies=False):
    """The computer stalls for a while: one message, a rest with the stick closed, and it goes on by itself."""
    with tempfile.TemporaryDirectory() as folder:
        path = os.path.join(folder, 'fault')
        def set_fault(word):
            with open(path, 'w') as f: f.write(word)
        set_fault('ok')
        b = Bridge('--lib', mock, '--reopen-after', '3', *args, env={'MOCK_FAULT': path})
        page = Page(b.port)
        page.s.settimeout(25)
        page.send(cmd='sweep', startMHz=5600, stopMHz=6000)
        opens = lambda: sum('mock: open' in l for l in b.lines)
        for i in range(4):
            assert all(isinstance(m, bytes) for m in page.collect(1.5))
            set_fault('overrun')
        while not isinstance(m := page.receive(), dict): pass
        assert m['type'] == 'error' and 'opened again in 3 s' in m['message'], m
        b.wait_for('opened again in 3 s')          # the log reaches this test a little after the page's message
        assert opens() == 4 and sum('mock: close' in l for l in b.lines) == 4, b.lines
        begun = time.time()
        if dies:
            set_fault('hang')                      # now it really needs a replug, after one more rest
            messages = [page.receive(), page.receive()]
            assert 'goes on by itself' in messages[0]['message'] and 'Unplug the stick' in messages[1]['message'], messages
            time.sleep(1)
            before = opens()
            set_fault('gone')
            time.sleep(1)
            set_fault('ok')
            assert isinstance(page.receive(), bytes)
            time.sleep(0.2)
            assert opens() == before + 1, b.lines
        else:
            for i in range(20):                    # a dragged slider neither shortens the rest nor adds a try
                page.send(cmd='gain', lna=i % 4, lpf=4, digital=0)
                time.sleep(0.05)
            page.send(cmd='rx')
            page.send(cmd='sweep', startMHz=5700, stopMHz=5900)
            while not isinstance(page.receive(), bytes): pass
            assert 2.8 < time.time() - begun < 4.5 and opens() == 5, (time.time() - begun, b.lines)
            assert len([m for m in page.collect(3) if isinstance(m, bytes)]) > 300
        took = time.time() - begun
        b.stop()
        print(f'computer stalls{" " + " ".join(args) if args else ""}{", then the stick hangs" if dies else ""}: goes on by itself' + ('' if not dies else ' after the replug'))


def stalled_page():
    b = Bridge('--fake')
    page = Page(b.port)
    page.s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
    page.send(cmd='sweep', startMHz=5600, stopMHz=6000)
    time.sleep(2)                                    # never reads: the bridge's send blocks
    _, took = b.stop(lambda b: b.p.send_signal(signal.SIGTERM))
    print(f'page that stopped reading: closed in {took:.2f} s')


def files():
    with tempfile.TemporaryDirectory() as d:
        ui = Path(d) / 'ui'
        ui.mkdir()
        (ui / 'index.html').write_text('hello')
        (ui / 'a.js').write_text('1')
        (Path(d) / 'secret').write_text('no')
        b = Bridge('--fake', '--ui', str(ui))
        r = urllib.request.urlopen(f'http://127.0.0.1:{b.port}/')
        assert r.read() == b'hello' and r.headers['Cross-Origin-Embedder-Policy'] == 'require-corp'
        r = urllib.request.urlopen(f'http://127.0.0.1:{b.port}/a.js?x=1')
        assert r.headers['Content-Type'] == 'text/javascript'
        for path in ('/../secret', '/%2e%2e/secret', '//etc/passwd', '/nothing'):
            s = socket.create_connection(('127.0.0.1', b.port))
            s.sendall(f'GET {path} HTTP/1.1\r\n\r\n'.encode())
            assert b'404' in s.recv(100), path
        second = subprocess.run([exe, '--fake', '--port', str(b.port)], capture_output=True, text=True)
        assert second.returncode == 1 and 'already running' in second.stderr
        b.stop()
    print('page files, path checks, second instance: ok')


def mocked(name, env, expect, *args, seconds=3, steps=12):
    b = Bridge('--lib', mock, *args, env=env)
    page = Page(b.port)
    page.send(cmd='sweep', startMHz=5600, stopMHz=6000, fftSize=1024)
    messages = page.collect(seconds)
    rows = [m for m in messages if isinstance(m, bytes)]
    assert len(rows) == len(messages), messages[-1]
    page.send(cmd='freq', hz=5_800_000_000)
    page.send(cmd='rx')
    assert any(len(m) == (32768 if '80' in args else 65536) for m in page.collect(1)), name
    page.send(cmd='gain', lna=9, lpf=4, digital=0)
    while not isinstance(m := page.receive(), dict): pass
    assert m['type'] == 'error'
    out, took = b.stop()
    assert 'FW_TUNE=1' in out and all(e in out for e in expect), out
    print(f'mock driver, {name}: {len(rows) / steps / seconds:.1f} sweeps/s, closed in {took:.2f} s')


def dragged(name, *args):
    """Sliders dragged at 100 messages/s: the stick gets few commands, and the newest one last."""
    b = Bridge('--lib', mock, *args)
    page = Page(b.port)
    def drag(send, seconds=2):
        since = len(b.lines)
        with ThreadPoolExecutor(1) as reading:     # receive() waits while the sweep pauses
            messages = reading.submit(page.collect, seconds + 1.5)
            for i in range(seconds * 100):
                send(i)
                time.sleep(0.01)
        rows = [m for m in messages.result() if isinstance(m, bytes)]
        assert rows, name                          # it goes on afterwards
        new = b.lines[since:]
        return [l for l in new if 'mock: gain' in l], [l for l in new if 'mock: sweep' in l], rows
    gain = lambda i: page.send(cmd='gain', lna=i % 4, lpf=4, digital=i // 20)
    page.send(cmd='sweep', startMHz=5600, stopMHz=6000, fftSize=1024)
    page.collect(1)
    gains, loads, _ = drag(gain)
    stick = 'host' not in args
    # Each gain change interrupts a stick-timed sweep once: one load per change, not two.
    assert 5 <= len(gains) <= (12 if stick else 25) and len(loads) == (len(gains) if stick else 0), (name, gains, loads)
    assert gains[-1].split()[-3:] == ['3', '4', '9'], gains
    _, moved, rows = drag(lambda i: page.send(cmd='sweep', startMHz=5300 + i, stopMHz=5700 + i, fftSize=1024))
    assert not stick or 5 <= len(moved) <= 12, moved
    assert min(struct.unpack_from('<Q', r)[0] for r in rows[-12:]) == 5_499_000_000, name
    page.send(cmd='freq', hz=5_800_000_000)
    page.send(cmd='rx')
    live, loads, _ = drag(gain)
    assert 5 <= len(live) <= 25 and not loads and live[-1].split()[-3:] == ['3', '4', '9'], (name, live, loads)
    b.stop()
    print(f'dragged sliders, {name}: 200 gains became {len(gains)} in a sweep and {len(live)} in the live view, 200 ranges {len(moved)} sweeps')


def broken(fault, *args):
    """A stick that hangs or is pulled out: one clear message, and after plugging it in again it goes on."""
    with tempfile.TemporaryDirectory() as folder:
        path = os.path.join(folder, 'fault')
        def set_fault(word):
            with open(path, 'w') as f: f.write(word)
        set_fault('ok')
        b = Bridge('--lib', mock, *args, env={'MOCK_FAULT': path})
        page = Page(b.port)
        page.s.settimeout(25)
        for command in ({'cmd': 'sweep', 'startMHz': 5600, 'stopMHz': 6000}, {'cmd': 'rx'}):
            page.send(**command)
            assert len(page.collect(1)) > 10
            set_fault(fault)
            begun = time.time()
            while not isinstance(m := page.receive(), dict): pass
            told = time.time() - begun
            assert m['type'] == 'error' and ('Plug it in' if fault == 'gone' else 'Unplug the stick') in m['message'], m
            page.send(cmd='gain', lna=2, lpf=4, digital=0)     # must neither fail nor touch the stick
            time.sleep(2)
            if fault == 'hang':
                set_fault('gone')
                time.sleep(1)
            opened = sum('mock: open' in l for l in b.lines)
            set_fault('ok')
            begun = time.time()
            assert isinstance(page.receive(), bytes)           # and no second message
            back = time.time() - begun
            assert len([m for m in page.collect(1) if isinstance(m, bytes)]) > 10
            assert sum('mock: open' in l for l in b.lines) == opened + 1, b.lines
        out, _ = b.stop()
        assert 'mock: gain 2 4 0' in out
        print(f'stick {fault}{" " + " ".join(args) if args else ""}: told after {told:.1f} s, goes on {back:.1f} s after the replug')


def narrow(rate, stop):
    """A range in one tuning, with the notch inside it: nearly every sample is used."""
    b = Bridge('--fake', '--rate', str(rate))
    page = Page(b.port)
    page.send(cmd='sweep', startMHz=5785, stopMHz=stop, fftSize=1024)
    page.collect(3)                                # the filter shape first
    page.rates.clear()
    page.collect(14)                               # losses that add up with every change of the tuning show
    begun = time.time()
    rows = page.collect(5)
    sent = len(rows) / (time.time() - begun)
    first = struct.unpack_from('<Q', rows[0])[0]
    assert len({r[:8] for r in rows}) == 1 and abs(((first - 5_785_000_000) / 19531.25 + 0.5) % 1 - 0.5) < 1e-3
    assert (len(rows[0]) - 8) // 4 * 19531.25 + first >= stop * 1e6 and first <= 5_785_000_000
    # Counting here depends on when this process gets to read; the bridge's own count over 2 s doesn't.
    assert 0.97 * 610.4 < sent < 620 and abs(page.rates[-1]['rowsPerSecond'] - sent) < 12, (sent, page.rates)
    # The median: a loss that grows with every retune lowers them all, a busy test computer only one.
    assert 0.985 * 610.4 < sorted(r['rowsPerSecond'] for r in page.rates[-5:])[2] < 620, page.rates
    line = [max(v) for v in zip(*(levels(r) for r in rows[-100:]))]
    if stop > 5806:
        peak = max(range(len(line)), key=line.__getitem__)
        assert min(abs(first + peak * 19531.25 - hz) for hz in (5_806e6, 5_800e6)) < 60e3, peak
    b.stop()
    print(f'{rate} MS/s, 5785-{stop} MHz: {sent:.0f} rows/s, {sent / 6.104:.1f}% of the signal')


def missing():
    """Started without a stick: the page loads and says so; plugged in, it works."""
    with tempfile.TemporaryDirectory() as folder:
        path = os.path.join(folder, 'fault')
        with open(path, 'w') as f: f.write('gone')
        b = Bridge('--lib', mock, '--ui', folder_with_page(folder), env={'MOCK_FAULT': path})
        assert urllib.request.urlopen(f'http://127.0.0.1:{b.port}/').status == 200
        page = Page(b.port)
        page.send(cmd='gain', lna=2, lpf=4, digital=0)
        page.send(cmd='sweep', startMHz=5600, stopMHz=6000)
        m = page.receive()
        assert m['type'] == 'error' and 'unplugged' in m['message'], m
        time.sleep(1)
        with open(path, 'w') as f: f.write('ok')
        assert isinstance(page.receive(), bytes) and len(page.collect(1)) > 300
        out, _ = b.stop()
        assert 'The page works already' in out
        with open(path, 'w') as f: f.write('gone')
        b = Bridge('--lib', mock, env={'MOCK_FAULT': path})
        b.stop()                                   # never plugged in
    print('started without a stick: says so, works once it is plugged in')


def slow_port():
    """Plugged in at USB 2 speed, at the start and later: the page is told that this is the reason."""
    with tempfile.TemporaryDirectory() as folder:
        path = os.path.join(folder, 'fault')
        def set_fault(word):
            with open(path, 'w') as f: f.write(word)
        set_fault('slow')
        b = Bridge('--lib', mock, env={'MOCK_FAULT': path})
        b.wait_for('USB 2 speed')
        page = Page(b.port)
        page.send(cmd='sweep', startMHz=5600, stopMHz=6000)
        for again in (True, False):
            m = page.receive()
            while isinstance(m, bytes) or 'unplugged' in m['message']: m = page.receive()
            assert m['message'].startswith('The stick is running at USB 2 speed') and 'another USB 3 port; then this goes on by itself.' in m['message'], m
            set_fault('gone')
            time.sleep(1)
            set_fault('ok')
            assert isinstance(page.receive(), bytes) and len([m for m in page.collect(1) if isinstance(m, bytes)]) > 300
            if again:
                set_fault('gone')
                time.sleep(1.5)
                set_fault('slow')
        b.stop()
    print('stick at USB 2 speed: the page is told why, works after a proper replug')


def folder_with_page(folder):
    with open(os.path.join(folder, 'index.html'), 'w') as f: f.write('<p>page')
    return folder


tests = [lambda: fake_stick('host'), lambda: fake_stick('stick'), lambda: wide('host'), lambda: wide('stick'), closed_console, overruns, stalled_page, files,
         lambda: narrow(80, 5815), lambda: narrow(80, 5830), lambda: narrow(40, 5815), lambda: narrow(80, 5800)]
if mock:
    tests += [slow_port, stalls, lambda: stalls('--scheduler', 'host'), lambda: stalls('--rate', '80'), lambda: stalls(dies=True), missing, lambda: broken('gone'), lambda: broken('hang'), lambda: broken('gone', '--scheduler', 'host'), lambda: broken('hang', '--rate', '80'),
              lambda: dragged('stick-timed'), lambda: dragged('PC-timed', '--scheduler', 'host'),
              lambda: mocked('stick-timed', {}, ['stick-timed']),
              lambda: mocked('80 MS/s', {}, ['stick-timed'], '--rate', '80', steps=9),
              lambda: mocked('sweep refused', {'MOCK_SWEEP': 'fail'}, ['not usable', 'PC-timed']),
              lambda: mocked('sweep silent', {'MOCK_SWEEP': 'silent'}, ['no steps from the stick', 'PC-timed'], seconds=6),
              lambda: mocked('overruns', {'MOCK_OVERRUN_MS': '1500'}, ['firmware state 9', 'stream restarted']),
              # An overrun that takes the driver long to clear up must not end the sweep or the stick's timing.
              lambda: mocked('slow overrun, stick', {'MOCK_OVERRUN_MS': '2500', 'MOCK_TEARDOWN_MS': '1800'}, ['stream restarted', 'stick-timed'], seconds=7),
              lambda: mocked('slow overrun, PC', {'MOCK_OVERRUN_MS': '2500', 'MOCK_TEARDOWN_MS': '1800'}, ['stream restarted', 'PC-timed'],
                             '--scheduler', 'host', seconds=7)]
# Every test has its own port, and they mostly wait, so two at a time don't disturb each other.
with ThreadPoolExecutor(2) as pool:
    for result in [pool.submit(test) for test in tests]:
        result.result()
print('all passed')
