# The BirriaSDR fast-sweep patch

`birriasdr-fast-sweep.patch` applies to [BirriaSDR](https://github.com/ot0tot/BirriaSDR) commit
`35439a93fd845c1105559382b17f35c1a0abb5b9`:

```sh
git clone https://github.com/ot0tot/BirriaSDR && cd BirriaSDR
git checkout 35439a93fd845c1105559382b17f35c1a0abb5b9
git apply ../driver/birriasdr-fast-sweep.patch
```

The build scripts in `scripts/` do this for you.

## What it changes

| File | Change |
|---|---|
| `firmware/iq_stream.S` | Non-blocking RF script engine (`script_step`), called between sample packets. |
| `src/chips/mt7921_image.h` | The rebuilt firmware image (1952 bytes). `tools/rebuild_firmware.py --check` verifies it against the source. |
| `src/chips/mt7921_boot.c` | Larger ROM command frame (1200 → 4200 bytes) for the bigger image. |
| `src/chips/mt7921_tune.c` | Uploads per-frequency scripts and rings the firmware doorbell. Caches the band setup. Optional readback skip. |
| `src/chips/mt7921_rf.c` | RF register shadow, burst writes, polling without sleeps. |
| `src/chips/mt7921_capture.c` | Clears the script cache when a stream starts. |
| `src/io.c`, `src/internal.h`, `src/chips/mt7921.h` | Status polls spin for the first 2 ms instead of sleeping, a USB transfer counter for the trace, and the new state fields. |
| `tests/test_core.c` | Expects the new image size. All 12 tests pass. |

## Switches

The patch changes nothing unless these environment variables are set. The bridge sets all of
them to `1` unless you set one yourself; an empty value switches it off, for example
`set BIRRIASDR_FW_TUNE=` before starting.

| Variable | Effect |
|---|---|
| `BIRRIASDR_FW_TUNE` | Retune inside the stick's firmware (≥ 4 GHz, needs a running stream). This is the big speed-up. |
| `BIRRIASDR_RF_SHADOW` | Don't rewrite RF registers that already hold the value. |
| `BIRRIASDR_RF_BURST` | Write consecutive RF registers in one USB transfer. |
| `BIRRIASDR_RF_NOPOLL` | Busy-poll the RF bridge without 1 ms sleeps. |
| `BIRRIASDR_FAST_TUNE` | Skip reading back the PLL lock after a retune. Calibration still runs. |
| `BIRRIASDR_TRACE_TUNE` | Print the time of every retune step to stderr (diagnostics). |

## Rebuilding the firmware

Editing `firmware/iq_stream.S` requires an `nds32le-elf` binutils 2.42 toolchain. Once you have
it, run `python tools/rebuild_firmware.py` to regenerate `mt7921_image.h`. The shipped image is
byte-identical to what this toolchain produces from the patched source.

## On-chip sweep

`birriasdr_sweep_start()` / `birriasdr_sweep_stop()` (see `include/birriasdr.h` in the patched
driver) let the stick step through up to 64 frequencies by itself. The PC sends nothing during
the sweep. Retune and settling samples are dropped on the stick, and each packet carries its
step number in the event header. A small random delay per pass keeps the sweep from staying in
step with periodic signals such as Wi-Fi beacons.

Gain and frequency changes return BUSY during a sweep: stop, change, start again. At 80 MS/s the
stick pauses its samples during a retune or gain change from the PC, because the control transfers
would overrun it. The pause passes the emulator but is **not yet tested on a stick**.

Samples skipped in a pause are not reported to the caller, so discard what surrounds a retune.

The driver limits control transfers during a stream to 1000 a second on average, with bursts of
256. A test that sent about 2900 a second at 80 MS/s was followed by a stick that no longer
opened. The limit is a margin, not a measured threshold, and is also not yet tested on a stick.
It slows down PC-timed sweeps at 80 MS/s; sweeps timed by the stick hardly use control transfers.

`birriasdr_set_tuner_bandwidth(dev, 60000000)` at 80 MS/s puts the 40 MHz analog filter in front of
the 80 MHz digital one. Use it with the middle 45 MHz of each step: with 70 MHz steps and both
filters wide, a signal just outside a step shows up as a ghost 80 MHz away, only 12 dB weaker.

Some packets arrive shifted by exactly 2 samples against their neighbours, with this patch and
without it. A spectrum inside one packet (2048 samples) is not affected; a demodulator that runs
across packets has to tolerate the phase step.

## Building the firmware without a toolchain

`python driver/tools/nds32asm.py firmware/iq_stream.S src/chips/mt7921_image.h` assembles the
subset of NDS32 this program uses. With `--check` it compares instead of writing. It reproduces
the previously shipped image byte for byte. `python driver/tools/emu.py firmware/iq_stream.S`
runs the program against a modelled sample source, RF bus and USB DMA: run it before loading a
changed firmware.
