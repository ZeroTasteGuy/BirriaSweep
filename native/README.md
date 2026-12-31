# Native bridge

A replacement for `bridge/birria_bridge.py` in Rust: same page, same WebSocket protocol, same port.
One code base for Windows x64 and 64-bit ARM Linux (Raspberry Pi 4/5); no Python, no GPU.

**Why Rust?** It compiles to native code like C++ and has no garbage collector, so nothing pauses a
sweep. In a test on the same machine its FFT library was as fast as the C++ candidate (PFFFT) or
faster, and it picks AVX on a PC and NEON on a Pi by itself at run time. The compiler also checks
that threads share data safely, apart from the few marked lines around the sample ring.

## Run

    birria-bridge --lib DRIVER_FOLDER --ui PAGE_FOLDER --rate 80

`DRIVER_FOLDER` holds `birriasdr.dll` and `libusb-1.0.dll` (`libbirriasdr.so` on Linux) from a build
with `driver/birriasdr-fast-sweep.patch`. `--help` lists the options. Stop with Ctrl+C, by closing
the window, or from a script with `curl -X POST http://127.0.0.1:8075/quit`: all three close the
stick cleanly. Never kill the process.

## Build

**Ready-made:** the "Native bridge" workflow builds and tests `birria-bridge-windows-x64`,
`-linux-x64` and `-linux-arm64` on every push. The Windows program needs nothing installed.

**Windows:** needs the Rust toolchain besides the VS 2022 C++ Build Tools (it uses their linker; no
CMake). Install it with `winget install Rustlang.Rustup`, then in this folder:

    cargo build --release        ->  target\release\birria-bridge.exe

**Raspberry Pi OS 64-bit / Linux:** `curl https://sh.rustup.rs -sSf | sh`, then the same command.
For the USB reader to get real-time priority, run as root or allow `rtprio` in `limits.conf`.

## How it works

    USB thread (driver) --> sample ring --> FFT thread --> WebSocket
                               ^
    sweep timing: the stick itself, or this program

- **The USB thread never waits.** It copies samples into a 4-million-sample ring and does a few
  atomic stores: no lock, no system call. A consumer that is too slow loses its window, not the USB
  stream.
- **Stick-timed sweep** (`birriasdr_sweep_start`): used when the driver has it. Each finished step
  is processed while the stick is already on the next ones. If the driver refuses or stays silent,
  the bridge falls back to:
- **PC-timed sweep:** the bridge estimates from the arrival times when the stick has *captured* the
  last sample of a step and starts the next retune at that moment, up to one USB transfer (0.4 ms)
  before the samples arrive. `--scheduler host|stick` forces one of the two.
- **Few commands to the stick.** Too many control transfers can hang it. While a slider is dragged,
  only the newest gain or range is applied: at most 4 sweep loads or 10 gain changes a second.
- **Overruns:** the stream is reopened at most three times a minute. Every window that touches the
  gap is dropped.
- **No stick at the start:** the page loads all the same and says what is missing.
- **Repeated stops:** when a busy computer makes the stream stop a fourth time within a minute, the
  bridge closes the stick, waits 20 s and opens it again by itself. If it stops again it waits up to
  60 s, five times at most in 15 minutes. It asks for a replug only if the stick doesn't open.
- **Stick at USB 2 speed:** the driver refuses it. The bridge reads the speed from libusb and tells the
  page that this is the reason.
- **Hung or unplugged stick:** after two failed starts the bridge leaves the stick alone and tells the
  page to plug it in again. It then carries on with the same view by itself.
- **More sweeps than a page can draw** are combined in whole numbers, keeping the peak of every bin,
  down to about 60 per second (`--max-sweeps`, 0 = send all). Peak-hold raises the noise floor
  slightly; the bench always counts and reports every sweep.

- **Every second** the page gets `{"type":"rate","sweepsPerSecond":…,"rowsPerSecond":…}`, because it
  can't count sweeps that were combined. The Python bridge doesn't send this.

The picture differs from the Python bridge's in three intended ways; everything else is the same to
0.01 dB (`tests/compare_with_python.py`).

**Ghosts at 80 MS/s.** Each step uses the middle 45 MHz behind a 60 MHz filter setting. With 70 MHz
steps, a Wi-Fi beacon also appeared 80 MHz away, only 12 dB weaker; now it is about 26 dB weaker.

**Filter shape.** The Python bridge learns the receive filter's shape as
the median over 24 steps. When signals fill half of the steps at the same place (a few steps, or
several video transmitters), it learns the signals and then subtracts them: in a simulation with all
eight Raceband channels on, by up to 23 dB. This bridge estimates the noise underneath, refuses
shapes that no filter has, and doesn't learn from ranges with fewer than five steps. For those it
sweeps the whole band once for up to 1.5 s before it starts.

**Short bursts.** The FFTs overlap by half. Without that, a 10 us burst could lose 36 dB when it fell
between two FFTs; now at most 6 dB.

**Narrow ranges.** A range that fits in one step (35 MHz, 45 MHz at 80 MS/s) is received without
retuning. Up to about 17 MHz (21 MHz at 80 MS/s) the DC notch is just outside it and nothing is
missed. In wider ones the notch lies in the middle, so two tunings take turns of 0.5 s. About 1% of
the time is lost to the changes, and a strip of 0.8 MHz shows what the other tuning received there
0.5 s earlier; after the first turn nothing is made up. The Python bridge drew a line across it.

A signal inside the DC notch (0.8 MHz around each tuned frequency, moved between passes) is filled
from the pass before, so it appears and disappears a pass or two late.

## Measure

    birria-bridge --lib DIR --rate 80 --bench 5080 6185 --seconds 60 --csv spectrum.csv
    birria-bridge --lib DIR --probe-settle 5650 5800

The first prints sweeps per second, restarts, median and highest level as one JSON line. The second
shows how long after a PC-timed retune the samples are disturbed; `--settle-us` must be longer.

## Raspberry Pi: will it keep up? (estimate)

Not measured on a Pi. The ARM build passes `known_signals.py` under emulation, which says nothing
about speed. The numbers below come from its counted instructions, assuming 0.8 to 1.6 instructions
per clock on a Pi 4 (1.8 GHz) and 2 to 3 on a Pi 5 (2.4 GHz), and from published
[Pi 4](https://openbenchmarking.org/result/2110013-IB-PI4BENCH082&export=txt&grw&rdt) and
[Pi 5](https://www.cnx-software.com/2023/11/05/raspberry-pi-5-review-raspberry-pi-os-bookworm-benchmarks-power-consumption/)
benchmarks.

| At 80 MS/s | Needs | Pi 4 | Pi 5 |
|---|---|---|---|
| Stick-timed sweep: FFT thread | 1.07 M instructions per 0.61 ms step | 0.37-0.74 ms, borderline | 0.15-0.22 ms, fine |
| Sweep: USB and memory | 107 MB/s, copied about 4 times | about 17% of memory speed, fine | about 8%, fine |
| Narrow or live view: USB | 320 MB/s without a break | about the port's limit, likely overruns | disks reach 388 MB/s, little margin |
| Narrow view: FFT thread | 9.3 M instructions per 1.64 ms | 3.2-6.4 ms, sees 25-50% of the signal | 1.3-1.9 ms, borderline |

At 40 MS/s the USB load of the narrow and live views halves. A computer that is too slow skips
steps: the picture stays right and only gets slower.

## Test (no stick)

    cargo test --release
    python tests/known_signals.py            # known signals: place, level, seams, notch, bursts
    python tests/compare_with_python.py      # same samples through both bridges
    python tests/end_to_end.py target/release/birria-bridge [MOCK_DRIVER_DIR]
    python tests/soak.py target/release/birria-bridge [MOCK_DRIVER_DIR] --minutes 70 -- --rate 80

The mock driver (`tests/mock_birriasdr.c`) has the real one's limit of 1000 control transfers a second.
With it a PC-timed sweep reaches only about 200 steps a second, because each retune takes about five
transfers. Sweeps timed by the stick are not affected.

`--fake` runs everything against a synthetic stick in real time. While "retuning" it delivers loud
garbage, so a wrongly timed window is visible at once.
