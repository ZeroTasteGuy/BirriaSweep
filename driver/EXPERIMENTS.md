# Driver experiments

Not tested on a stick yet. Apply `experiments.patch` on top of `birriasdr-fast-sweep.patch`.
Each one is off unless its environment variable is set.

| Variable | Effect | Source |
|---|---|---|
| `BIRRIASDR_EXP_DMA=1` | DMA lengths 48 + 8192 instead of 44 + 8196, against lines shifted by two samples | luigifcruz/BirriaSDR 3b22772 |
| `BIRRIASDR_EXP_FILTER=4` or `12` | the rest of the 80 MHz filter setup, with the capture tap before (4) or after (12) the digital channel filter | luigifcruz/BirriaSDR 3b22772; tap 12: MtkWifiRev/Mtk79ICAP 407ec10, Tangy-Soup/BirriaSDR-windows c138fb8 |
| `BIRRIASDR_EXP_BAND=1` | VCO preset 0x15, 6 GHz profile bit from 5925 MHz, calibration result per sweep step in the upper half of the reported microseconds (0 or 0xffff: failed) | luigifcruz/BirriaSDR 3b22772 |

With tap 4, an earlier version of the filter setup did not change the ghosts on our stick.
