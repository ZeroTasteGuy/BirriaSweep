//! BirriaSweep bridge: an MT7921AU/MT7961 Wi-Fi stick as a spectrum analyser in the browser.
//!
//! Browsers can't open this stick over WebUSB on Windows (it needs libusbK), so this program opens
//! it with the BirriaSDR native library and serves it to the BrowSDR page: the page itself over
//! http://127.0.0.1:8075/ and the samples over a WebSocket on the same port. It speaks the same
//! protocol as bridge/birria_bridge.py; see docs/HOW_IT_WORKS.md.

mod driver;
mod dsp;
mod fake;
mod level;
mod log;
mod ring;
mod server;
mod session;
mod stick;
mod sys;
mod tools;
mod watch;

use driver::{error, Driver, Error, Native};
use log::log;
use dsp::Detector;
use session::Config;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use stick::Stick;

const HOSTED_PAGE: &str = "https://zerotasteguy.github.io/BrowSDR_Sweep/"; // always allowed to connect

const HELP: &str = "\
BirriaSweep bridge: an MT7921AU Wi-Fi stick as a spectrum analyser in the browser

  --lib DIR              folder with birriasdr.dll and libusb-1.0.dll (libbirriasdr.so on Linux)
  --ui DIR               folder with the built BrowSDR page (default: ui/ next to this program)
  --port N               default 8075
  --host ADDRESS         address to listen on (default 127.0.0.1, this computer only)
  --no-browser           don't open the page in the browser
  --allow-origin URL     also accept a page hosted at this origin, e.g. https://example.github.io
  --rate 40|80           MS/s; 80 is experimental (45 MHz per sweep step) and can overrun
  --capture N            samples per sweep step, multiple of 2048 (default 16384; fewer = noisier)
  --settle-us N          microseconds discarded after each retune (default 250, at 80 MS/s 950, or 400
                         samples when the stick times the sweep); measure with --probe-settle
  --scheduler MODE       auto: the stick times the sweep itself if its driver can; host; stick
  --batch N              samples per native callback, multiple of 2048 (default 2048)
  --usb-queue N          USB transfers queued in the driver, 4-256 (default 0: the driver's choice)
  --reopen-after N       seconds the stick rests after repeated stops before it is opened again (20)
  --read-priority N      thread priority of the USB reader (0 normal, 1 above normal)
  --flat-steps N         sweep steps per update of the learned filter shape (default 24, 0 = off)
  --max-sweeps N         combine faster sweeps, keeping peaks, to about N/s (default 60, 0 = send all)
  --watch-ms X           a range that fits in one tuning gives one row per this many ms (default 1.6)
  --watch-detector D     peak shows short bursts, mean gives a steadier floor (default peak)
  --dc-offset-mhz X      tuning offset that hides the stick's DC notch (default 2, 0 = leave it)

Without a page:
  --bench START STOP     sweep this range (MHz) and print sweeps per second and levels
  --seconds X            how long (default 10)
  --fft N                bins per 20 MHz, as the page asks for (default 1024)
  --csv FILE             write the averaged spectrum
  --probe-settle A B     measure when samples are usable after a retune from A to B (MHz)

Without a stick:
  --fake                 synthetic signals in real time, with garbage while retuning
  --fake-retune-us N     duration of a fake retune (default 750, 400 when it sweeps by itself)
  --fake-overrun-ms N    the fake stream overruns this long after each start

Stop with Ctrl+C or: curl -X POST http://127.0.0.1:8075/quit. Never kill it hard: the stick then
needs to be replugged.";

struct Args {
    lib: Option<PathBuf>,
    ui: Option<PathBuf>,
    host: String,
    port: u16,
    browser: bool,
    origins: Vec<String>,
    scheduler: String,
    batch: u32,
    queue: u32,
    priority: i32,
    bench: Option<(i64, i64)>,
    seconds: f64,
    fft: i64,
    csv: Option<PathBuf>,
    probe: Option<(f64, f64)>,
    fake: bool,
    fake_retune_us: Option<u32>,
    fake_overrun_ms: Option<u32>,
    rest_s: u32,
    config: Config,
}

fn parse(mut argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args {
        lib: None,
        ui: None,
        host: "127.0.0.1".into(),
        port: 8075,
        browser: true,
        origins: vec!["https://zerotasteguy.github.io".into()],
        scheduler: "auto".into(),
        batch: 2048,
        queue: 0,
        priority: 1,
        bench: None,
        seconds: 10.0,
        fft: 1024,
        csv: None,
        probe: None,
        fake: false,
        fake_retune_us: None,
        fake_overrun_ms: None,
        rest_s: 20,
        config: Config {
            rate: 40_000_000,
            span_hz: 35_000_000,
            capture: 16384,
            settle_us: None,
            dc_offset_hz: 2e6,
            flat_steps: 24,
            max_sweeps: 60.0,
            watch_samples: 0,
            watch_detector: Detector::Peak,
        },
    };
    let mut watch_ms = 65536.0 / 40e6 * 1e3;
    fn number<T: std::str::FromStr>(argv: &mut impl Iterator<Item = String>, name: &str) -> Result<T, String> {
        let text = argv.next().ok_or(format!("{name} needs a value"))?;
        text.parse().map_err(|_| format!("{name}: '{text}' is not a valid value"))
    }
    while let Some(name) = argv.next() {
        let v = &mut argv;
        match name.as_str() {
            "--lib" => a.lib = Some(number(v, &name)?),
            "--ui" => a.ui = Some(number(v, &name)?),
            "--host" => a.host = number(v, &name)?,
            "--port" => a.port = number(v, &name)?,
            "--no-browser" => a.browser = false,
            "--allow-origin" => a.origins.push(number(v, &name)?),
            "--rate" => match number(v, &name)? {
                40 => {}
                // The middle 45 MHz only: beyond that, neighbours fold back into the step as ghosts.
                80 => (a.config.rate, a.config.span_hz) = (80_000_000, 45_000_000),
                _ => return Err("--rate is 40 or 80".into()),
            },
            "--capture" => a.config.capture = (number::<usize>(v, &name)? / 2048 * 2048).clamp(2048, 32768),
            "--settle-us" => a.config.settle_us = Some(number::<u32>(v, &name)?.min(10_000)),
            "--scheduler" => {
                a.scheduler = number(v, &name)?;
                if !["auto", "host", "stick"].contains(&a.scheduler.as_str()) {
                    return Err("--scheduler is auto, host or stick".into());
                }
            }
            "--batch" => a.batch = (number::<u32>(v, &name)? / 2048 * 2048).clamp(2048, 262_144),
            "--usb-queue" => a.queue = number(v, &name)?,
            "--read-priority" => a.priority = number(v, &name)?,
            "--flat-steps" => a.config.flat_steps = number(v, &name)?,
            "--max-sweeps" => a.config.max_sweeps = number(v, &name)?,
            "--watch-ms" => watch_ms = number(v, &name)?,
            "--watch-detector" => {
                a.config.watch_detector = match number::<String>(v, &name)?.as_str() {
                    "peak" => Detector::Peak,
                    "mean" => Detector::Mean,
                    _ => return Err("--watch-detector is peak or mean".into()),
                }
            }
            "--dc-offset-mhz" => a.config.dc_offset_hz = number::<f64>(v, &name)?.clamp(0.0, 10.0) * 1e6,
            "--pipeline" => {} // the Python bridge's option; always on here
            "--bench" => a.bench = Some((number(v, &name)?, number(v, &name)?)),
            "--seconds" => a.seconds = number(v, &name)?,
            "--fft" => a.fft = number(v, &name)?,
            "--csv" => a.csv = Some(number(v, &name)?),
            "--probe-settle" => a.probe = Some((number(v, &name)?, number(v, &name)?)),
            "--fake" => a.fake = true,
            "--fake-retune-us" => a.fake_retune_us = Some(number(v, &name)?),
            "--fake-overrun-ms" => a.fake_overrun_ms = Some(number(v, &name)?),
            "--reopen-after" => a.rest_s = number::<u32>(v, &name)?.clamp(1, 600),
            _ => return Err(format!("unknown option {name} (see --help)")),
        }
    }
    a.config.watch_samples = ((watch_ms * a.config.rate as f64 / 1000.0).round() as usize).clamp(2048, 262_144);
    Ok(a)
}

fn run(mut args: Args) -> Result<(), Error> {
    let here = std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)).unwrap_or_default();
    let named = args.ui.is_some();
    let folder = args.ui.take().unwrap_or_else(|| here.join("ui"));
    let ui = folder.canonicalize().ok().filter(|p| p.join("index.html").is_file());
    if named && ui.is_none() {
        return Err(error(format!("no index.html in {}", folder.display())));
    }
    // Take the port before touching the stick: a second bridge must not disturb the first.
    let tool = args.bench.is_some() || args.probe.is_some();
    let listener = if tool {
        None
    } else {
        Some(std::net::TcpListener::bind((args.host.as_str(), args.port)).map_err(|e| {
            error(format!("Port {}: {e}. Is the bridge already running in another window?", args.port))
        })?)
    };
    let rate = args.config.rate;
    let driver: Box<dyn Driver> = if args.fake {
        Box::new(fake::Fake::new(rate, args.fake_retune_us, args.fake_overrun_ms, args.scheduler != "host"))
    } else {
        let lib = args
            .lib
            .or_else(|| driver::find_library(&here))
            .ok_or(error("BirriaSDR libraries not found; pass --lib FOLDER (see docs/INSTALL.md)"))?;
        log!("library: {}", lib.display());
        Box::new(Native::load(&lib, rate, args.batch, args.queue, args.priority)?)
    };
    if args.scheduler == "stick" && !driver.can_sweep() {
        return Err(error("this driver build has no birriasdr_sweep_start; use --scheduler host"));
    }
    let (stick, problem) = Stick::open(driver, rate, args.rest_s);
    if let Some(e) = problem {
        let check = stick.slow_port().unwrap_or(
            "Check: stick in a USB 3 port, libusbK driver installed (docs/INSTALL.md), no other program using it",
        );
        let text = format!("Could not open the stick: {e}\n{check}.");
        if tool || sys::stopping() {
            let _ = stick.close();
            return Err(error(text));
        }
        log!("{text}\nThe page works already. It uses the stick as soon as it is plugged in.");
    }
    if args.scheduler == "host" {
        stick.use_sweep.store(false, Ordering::Relaxed);
    }
    // From here on every way out goes through stick.close(), a panic included.
    let config = args.config;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some((a, b)) = args.probe {
            return tools::probe_settle(stick, rate, (a * 1e6) as u64, (b * 1e6) as u64, 200);
        }
        if let Some(range) = args.bench {
            return tools::bench(stick, &config, range, args.fft, args.seconds, args.csv.as_deref());
        }
        let url = format!("http://127.0.0.1:{}/", args.port);
        log!("BirriaSweep bridge running. Keep this window open; close it with Ctrl+C.");
        if ui.is_some() {
            log!("Page: {url}");
            if args.browser {
                sys::open_browser(&url);
            }
        } else {
            let extra = if args.port == 8075 { String::new() } else { format!("; add ?bridge=ws://127.0.0.1:{}", args.port) };
            log!("Bridge only: open {HOSTED_PAGE} (or your own BrowSDR page) and choose \"Wi-Fi stick (BirriaSDR bridge)\"{extra}");
        }
        let server = server::Server::new(stick, config, ui, args.origins);
        server.serve(listener.expect("bound above")).map_err(|e| error(e.to_string()))
    }));
    let closed = stick.close();
    log!("{}", if closed.is_ok() { "stick closed" } else { "the stick was not closed cleanly" });
    result.unwrap_or_else(|_| Err(error("internal error"))).and(closed)
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if argv.first().is_some_and(|a| a == "--dsp") {
        return if tools::dsp().is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    sys::install_stop_handler();
    sys::prefer_this_process();
    let result = parse(argv.into_iter()).map_err(error).and_then(run);
    log::flush();
    sys::CLOSED.store(true, Ordering::SeqCst);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
