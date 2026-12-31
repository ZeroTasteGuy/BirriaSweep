/* A stand-in for the BirriaSDR library, to test how the bridge drives the real C interface: the
 * order of calls, restarts and the clean close. Build it against the driver's own header:
 *   cc -shared -fPIC -I BirriaSDR/include tests/mock_birriasdr.c -o DIR/libbirriasdr.so -lpthread
 * MOCK_OVERRUN_MS ends each stream that long after its start, after MOCK_TEARDOWN_MS (default 50)
 * during which control calls return BUSY, as in the real library; MOCK_SWEEP=fail|silent breaks the
 * sweep. MOCK_FAULT names a file whose first word breaks things while it runs: overrun or io (once),
 * hang (until gone), gone (unplugged), slow (plugged in at USB 2 speed), anything else for none. Control transfers cost time and are
 * limited like in the driver (src/io.c), with the numbers of transfers its functions make. Misuse that would wedge a real stick prints "MISUSE". */
#include <birriasdr.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

struct birriasdr_dev { atomic_int reading, dying, cancel, sweeping; uint32_t rate, count, samples, settle;
                       uint64_t hz[80]; birriasdr_sweep_cb_t step; void *step_context; pthread_mutex_t lock; };
static struct birriasdr_dev device = {.lock = PTHREAD_MUTEX_INITIALIZER};
static atomic_int opened;

static void misuse(const char *what) { printf("MISUSE: %s\n", what); fflush(stdout); }
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }
static void until(double t);
static atomic_int hung;

/* The driver's limit: 1000 control transfers a second on average, in bursts of up to 256. */
static double due, second; static int streaming, inside, worst; static long total;
static void reserve(int n) { if (streaming && due > now() && due + n * 1e-3 > now() + 0.256) until(due + n * 1e-3 - 0.256); }
static void transfers(int n)
{
    while (n--) {
        reserve(1);
        double t = now();
        if (streaming) {
            due = (due > t ? due : t) + 1e-3;
            if (t - second > 1) { second = t; inside = 0; }
            ++total;
            if (++inside > worst) worst = inside;
        }
        until(t + 60e-6);
    }
}

enum { OK, OVERRUN, IO_ERROR, HANG, GONE, SLOW };
static int fault(void)
{
    static atomic_int last; static _Atomic double read_at;
    const char *path = getenv("MOCK_FAULT");
    char word[16] = "";
    if (!path || now() - atomic_load(&read_at) < 0.02) return atomic_load(&last);
    atomic_store(&read_at, now());
    FILE *f = fopen(path, "r");
    if (f) { if (fscanf(f, "%15s", word) != 1) *word = 0; fclose(f); }
    int is = !strcmp(word, "overrun") ? OVERRUN : !strcmp(word, "io") ? IO_ERROR : !strcmp(word, "hang") ? HANG : !strcmp(word, "gone") ? GONE : !strcmp(word, "slow") ? SLOW : OK;
    if (is == HANG) atomic_store(&hung, 1);
    if (is == GONE) atomic_store(&hung, 0);
    atomic_store(&last, is);
    return is;
}
static void clear_fault(void) { FILE *f = fopen(getenv("MOCK_FAULT"), "w"); if (f) fclose(f); until(now() + 0.03); fault(); }
/* What every control call meets first. */
static int trouble(void)
{
    if (fault() == GONE) return BIRRIASDR_ERROR_NO_DEVICE;
    if (atomic_load(&hung)) { until(now() + 1); return BIRRIASDR_ERROR_TIMEOUT; }
    return 0;
}
int birriasdr_get_device_count(void) { return fault() == GONE ? 0 : 1; }
/* The part of libusb that the bridge asks for the speed: a hub and the stick. */
static void *usb_devices[] = {&usb_devices[0], &usb_devices[1], NULL};
int libusb_init(void **context) { *context = usb_devices; return 0; }
void libusb_exit(void *context) { if (context != usb_devices) misuse("libusb context"); }
ssize_t libusb_get_device_list(void *context, void ***list) { (void)context; *list = usb_devices; return fault() == GONE ? 1 : 2; }
void libusb_free_device_list(void **list, int unref) { if (list != usb_devices || !unref) misuse("libusb list"); }
int libusb_get_device_descriptor(void *device, uint8_t d[18])
{ static const uint8_t ids[2][4] = {{0x6b, 0x1d, 2, 0}, {0x8d, 0x0e, 0x61, 0x79}}; memset(d, 0, 18); memcpy(d + 8, ids[device == &usb_devices[1]], 4); return 0; }
int libusb_get_device_speed(void *device) { return device == &usb_devices[1] && fault() != SLOW ? 4 : 3; }

static void until(double t) { while (now() < t) { struct timespec d = {0, 50000}; nanosleep(&d, NULL); } }

int birriasdr_open_ex(birriasdr_dev_t **dev, uint32_t index, uint32_t flags)
{
    if (atomic_exchange(&opened, 1)) misuse("opened twice");
    if (index || (flags & 3) != 3) misuse("open flags");
    if (fault() == GONE) { atomic_store(&opened, 0); return BIRRIASDR_ERROR_NO_DEVICE; }
    if (fault() == SLOW) { atomic_store(&opened, 0); return BIRRIASDR_ERROR_UNSUPPORTED; }
    printf("mock: open, FW_TUNE=%s\n", getenv("BIRRIASDR_FW_TUNE") ? getenv("BIRRIASDR_FW_TUNE") : "unset"); fflush(stdout);
    *dev = &device; return 0;
}
int birriasdr_close(birriasdr_dev_t *d)
{
    if (atomic_load(&d->reading)) misuse("closed during a read");
    if (!atomic_exchange(&opened, 0)) misuse("closed twice");
    printf("mock: close\n"); fflush(stdout); return 0;
}
int birriasdr_set_sample_rate(birriasdr_dev_t *d, uint32_t r) { d->rate = r; return 0; }
int birriasdr_set_tuner_bandwidth(birriasdr_dev_t *d, uint32_t b) { return b == d->rate || (b == 60000000 && d->rate == 80000000) ? 0 : -1; }
int birriasdr_set_tuner_gain_mode(birriasdr_dev_t *d, int manual) { (void)d; return manual == 1 ? 0 : -1; }
int birriasdr_set_gain_codes(birriasdr_dev_t *d, const struct birriasdr_gain *g)
{ if (atomic_load(&d->sweeping) || atomic_load(&d->dying)) return BIRRIASDR_ERROR_BUSY;
  if (atomic_load(&d->reading)) { int e = trouble(); if (e) return e; if (d->rate == 80000000) reserve(200); transfers(30); }
  printf("mock: gain %d %d %d\n", g->lna, g->lpf, g->digital); fflush(stdout); return g->lna <= 3 ? 0 : -1; }
int birriasdr_set_center_freq(birriasdr_dev_t *d, uint64_t hz)
{
    if (!atomic_load(&opened)) misuse("tuned while closed");
    if (atomic_load(&d->sweeping)) misuse("tuned during a sweep");
    if (atomic_load(&d->dying)) return BIRRIASDR_ERROR_BUSY;
    /* A script on the chip: start it, wait, ask for the result about four times. At 80 MS/s also the pause. */
    if (atomic_load(&d->reading)) {
        int e = trouble();
        if (e) return e;
        if (d->rate == 80000000) { transfers(1); reserve(200); transfers(3); }
        transfers(1); until(now() + 500e-6); transfers(d->rate == 80000000 ? 5 : 4);
    }
    return hz > 4000000000ull && hz < 8000000000ull ? 0 : BIRRIASDR_ERROR_UNSUPPORTED;
}
int birriasdr_read_async(birriasdr_dev_t *d, birriasdr_read_async_cb_t cb, void *context, uint32_t depth, uint32_t n)
{
    static int16_t iq[2 * 262144];
    const char *limit = getenv("MOCK_OVERRUN_MS");
    double start = now(), t = start;
    uint64_t first = 0;
    int result = 0;
    (void)depth;
    if (atomic_exchange(&d->reading, 1)) misuse("read twice");
    atomic_store(&d->cancel, 0);
    if (atomic_load(&hung) || fault() == GONE) { until(now() + 1); atomic_store(&d->reading, 0); return fault() == GONE ? BIRRIASDR_ERROR_NO_DEVICE : BIRRIASDR_ERROR_TIMEOUT; }
    streaming = 1; second = now(); inside = 0; due = 0;
    for (unsigned i = 0; i < 2 * 262144; ++i) iq[i] = (int16_t)(rand() % 41 - 20);
    for (uint32_t step = 0; !atomic_load(&d->cancel); ) {
        if (limit && now() - start > atof(limit) / 1000) { result = BIRRIASDR_ERROR_OVERRUN; break; }
        int f = fault();
        if (f == OVERRUN || f == IO_ERROR) { result = f == OVERRUN ? BIRRIASDR_ERROR_OVERRUN : BIRRIASDR_ERROR_IO; clear_fault(); break; }
        if (f == GONE) { result = BIRRIASDR_ERROR_NO_DEVICE; break; }
        if (atomic_load(&hung)) { until(now() + 0.25); atomic_store(&d->dying, 1); until(now() + 2); result = BIRRIASDR_ERROR_OVERRUN; break; }
        pthread_mutex_lock(&d->lock);
        if (atomic_load(&d->sweeping)) {
            step %= d->count;
            t += 750e-6 + (double)(d->settle + d->samples) / d->rate;
            if (!getenv("MOCK_SWEEP")) d->step(iq, d->samples, step, step == 5, 750, d->step_context);
            ++step;
            pthread_mutex_unlock(&d->lock);
            until(t);
            continue;
        }
        pthread_mutex_unlock(&d->lock);
        step = 0;
        t += 16384.0 / d->rate;
        until(t);
        for (unsigned i = 0; i < 16384; i += n) { cb(iq, n, first, context); first += n; }
    }
    atomic_store(&d->dying, 1);
    streaming = 0;
    printf("mock: %ld control transfers, worst second %d\n", total, worst); fflush(stdout);
    until(now() + (getenv("MOCK_TEARDOWN_MS") ? atof(getenv("MOCK_TEARDOWN_MS")) / 1000 : 0.05));
    atomic_store(&d->sweeping, 0);
    atomic_store(&d->dying, 0);
    atomic_store(&d->reading, 0);
    return result;
}
int birriasdr_cancel_async(birriasdr_dev_t *d) { atomic_store(&d->cancel, 1); return 0; }
int birriasdr_get_stream_stats(birriasdr_dev_t *d, struct birriasdr_stream_stats *s)
{ memset(s, 0, sizeof *s); s->firmware_state = 9; s->reset_error = -7; return atomic_load(&d->reading) ? -4 : 0; }
const char *birriasdr_strerror(int e) { return e == BIRRIASDR_ERROR_OVERRUN ? "overrun" : "error"; }
#ifndef MOCK_OLD
int birriasdr_sweep_start(birriasdr_dev_t *d, const uint64_t *hz, uint32_t count, uint32_t samples, uint32_t settle,
                          birriasdr_sweep_cb_t cb, void *context)
{
    const char *mode = getenv("MOCK_SWEEP");
    if (count > 64 || samples % 2048 || samples > 32768 || settle < 256 || settle > 32768) return BIRRIASDR_ERROR_INVALID;
    if (mode && !strcmp(mode, "fail")) return BIRRIASDR_ERROR_UNSUPPORTED;
    if (atomic_load(&d->dying) || atomic_load(&d->sweeping)) return BIRRIASDR_ERROR_BUSY;
    if (!atomic_load(&d->reading)) misuse("sweep without a read");
    int e = trouble();
    if (e) return e;
    transfers(3); reserve(200); transfers(30 + 2 * count);
    pthread_mutex_lock(&d->lock);
    memcpy(d->hz, hz, count * sizeof *hz);
    d->count = count; d->samples = samples; d->settle = settle; d->step = cb; d->step_context = context;
    atomic_store(&d->sweeping, 1);
    pthread_mutex_unlock(&d->lock);
    printf("mock: sweep from %.1f MHz\n", hz[0] / 1e6); fflush(stdout);
    return 0;
}
int birriasdr_sweep_stop(birriasdr_dev_t *d)
{ if (atomic_load(&d->reading)) { int e = trouble(); if (e) return e; transfers(4); }
  pthread_mutex_lock(&d->lock); atomic_store(&d->sweeping, 0); pthread_mutex_unlock(&d->lock); return 0; }
#endif
