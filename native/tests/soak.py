"""Hours of sweeping at full speed: memory, lost steps, reaction time, recovery from faults, clean stop.

Usage:  python soak.py BRIDGE [MOCK_DRIVER_DIR] [--minutes 70] [-- bridge options]
With the mock driver, overruns, USB errors, hangs and unplugging are injected; without it the
bridge's own fake stick runs undisturbed. Prints one JSON line a minute and a summary.
"""
import json, os, random, re, struct, sys, tempfile, threading, time

argv, extra = (sys.argv[1:], []) if '--' not in sys.argv else (sys.argv[1:sys.argv.index('--')], sys.argv[sys.argv.index('--') + 1:])
minutes = 70.0
if '--minutes' in argv:
    at = argv.index('--minutes')
    minutes = float(argv[at + 1])
    del argv[at:at + 2]
mock = argv[1] if len(argv) > 1 else None
sys.argv = [sys.argv[0], *argv[:2]]
source = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'end_to_end.py')).read()
exec(source.split('\ndef check_rows')[0])          # Page and Bridge
ports = itertools.count(20000 + os.getpid() % 20000)
random.seed(1)

fault_file = tempfile.NamedTemporaryFile('w', delete=False).name
def set_fault(word):
    with open(fault_file, 'w') as f: f.write(word)
set_fault('ok')
b = Bridge(*(['--lib', mock] if mock else ['--fake']), *extra, env={'MOCK_FAULT': fault_file})
page = Page(b.port)
page.s.settimeout(40)
state = {'rows': 0, 'last': time.time(), 'gap': 0.0, 'errors': [], 'first': None, 'wanted': None, 'reaction': [], 'stop': False}

def read():
    while not state['stop'] and b.p.poll() is None:
        try:
            m = page.receive()
        except ValueError:                          # the bridge has closed the connection
            return
        now = time.time()
        if isinstance(m, dict):
            state['errors'].append(m['message'])
            continue
        state['gap'], state['last'] = max(state['gap'], now - state['last']), now
        state['rows'] += 1
        if state['wanted'] and struct.unpack_from('<Q', m)[0] == state['wanted'][0]:
            state['reaction'].append(now - state['wanted'][1])
            state['wanted'] = None
reader = threading.Thread(target=read, daemon=True)

def memory():
    text = open(f'/proc/{b.p.pid}/status').read()
    return int(re.search(r'VmRSS:\s+(\d+)', text)[1]), int(re.search(r'Threads:\s+(\d+)', text)[1])
def cpu():
    fields = open(f'/proc/{b.p.pid}/stat').read().split(') ')[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf('SC_CLK_TCK')

def sweep(start, stop):
    state['wanted'] = (start * 1_000_000, time.time())
    page.send(cmd='sweep', startMHz=start, stopMHz=stop, fftSize=1024)

sweep(5080, 6185)
reader.start()
begun, lost, behind, restarts, worst, used, history, recoveries, minute = time.time(), 0, 0, 0, 0.0, cpu(), [], [], 0
seen_lines = 0
while time.time() - begun < minutes * 60:
    minute += 1
    state.update(rows=0, gap=0.0, last=time.time())
    until = begun + minute * 60
    # A minute: full range, another range, gain changes, sometimes the narrow or the live view.
    time.sleep(20)
    start = 5080 + minute * 7 % 500
    sweep(start, start + 400)
    for i in range(10):
        page.send(cmd='gain', lna=i % 4, lpf=4, digital=0)
        time.sleep(1)
    calm_gap = state['gap']
    if mock:
        fault = ['overrun', 'io', 'gone', 'hang'][minute % 4]
        errors, rows = len(state['errors']), state['rows']
        set_fault(fault)
        time.sleep(8)
        if fault in ('gone', 'hang'):
            assert len(state['errors']) == errors + 1, (fault, state['errors'][errors:])
            set_fault('gone')
            time.sleep(1)
            set_fault('ok')
            time.sleep(4)
        else:
            assert len(state['errors']) == errors, state['errors'][errors:]
        rows = state['rows']
        time.sleep(1)
        assert state['rows'] > rows, f'no pictures after {fault}'
        recoveries.append(fault)
    if minute % 5 == 0:
        page.send(cmd='sweep', startMHz=5790, stopMHz=5805, fftSize=1024)
    elif minute % 5 == 2:
        page.send(cmd='freq', hz=5_800_000_000)
        page.send(cmd='rx')
    time.sleep(3)
    sweep(5080, 6185)
    time.sleep(max(0, until - time.time()))
    new, seen_lines = b.lines[seen_lines:], len(b.lines)
    for line in new:
        if m := re.search(r'\(worst ([\d.]+)\); lost (\d+), behind (\d+), restarts (\d+)', line):
            worst, lost, behind, restarts = max(worst, float(m[1])), lost + int(m[2]), int(m[3]), int(m[4])
    rss, threads = memory()
    history.append(rss)
    now_used = cpu()
    print(json.dumps({'minute': minute, 'rows': state['rows'], 'rss_kb': rss, 'threads': threads, 'cpu_percent': round((now_used - used) / 0.6, 1),
                      'lost': lost, 'behind': behind, 'restarts': restarts, 'worst_step_ms': worst,
                      'longest_gap_ms': round(calm_gap * 1e3, 1)}), flush=True)
    used = now_used
state['stop'] = True
out, took = b.stop()
r = sorted(state['reaction'])
print(json.dumps({'summary': f'{minute} minutes', 'faults': {f: recoveries.count(f) for f in set(recoveries)}, 'rss_kb first/10 min/last': [history[0], history[min(9, len(history) - 1)], history[-1]],
                  'lost': lost, 'behind': behind, 'restarts': restarts, 'worst_step_ms': worst, 'reaction_ms median/worst': [round(r[len(r) // 2] * 1e3), round(r[-1] * 1e3)],
                  'closed_s': round(took, 2), 'control': [l.strip() for l in b.lines if 'control transfers' in l][-1:]}))
