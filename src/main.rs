mod config;
mod ctl;
mod hwmon;
mod lianli;
mod nvml;
mod tui;
mod usbscan;
mod vram;

#[cfg(test)]
mod fake;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const USAGE: &str = "fanctl: find and control every fan, pump and temperature sensor

usage:
  fanctl                       live view (on a terminal)
  fanctl probe                 everything found: controllers, fans, pumps, sensors
  fanctl status                temperatures and every fan control, one line each
  fanctl set <control> <pct>   fixed duty, kept until auto (control id, 'chip/*' or 'all')
  fanctl auto <control>        back to its curve, or to its hardware's own control
  fanctl identify <control>    100 % then 30 % for a few seconds each, to find which fan it is
  fanctl run [config]          curve daemon (default /etc/fanctl.toml)

Control ids look like nct6799/pwm2, x53/pwm1, lianli/fan3, nvidia0/fan0.
Sensor ids look like k10temp/temp1 or k10temp/Tctl (chip/label), vram/temp (NVIDIA VRAM, root).
Changing fans needs root, or the sudo/wheel group while the service runs.";

enum Kind {
    Pwm(hwmon::Pwm),
    Hub { hub: usize, ch: u8 },
    Gpu { gpu: usize, fan: u32 },
}

/// How a control was driven before `identify` touched it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Before {
    /// Held at this duty.
    Duty(f64),
    /// The chip's own control: this pwmN_enable value.
    Mode(i64),
    /// The GPU driver's own fan curve.
    Auto,
}

struct Control {
    id: String,
    what: String,
    kind: Kind,
}

enum Src {
    File(std::path::PathBuf),
    Gpu(usize),
    /// VRAM of GPU n: the hottest module, or one module.
    Vram(usize, Option<u32>),
}

struct Sensor {
    id: String,
    label: Option<String>,
    src: Src,
}

struct Inv {
    chips: Vec<hwmon::Chip>,
    hubs: Vec<lianli::Hub>,
    nvml: Option<nvml::Nvml>,
    gpus: Vec<nvml::Gpu>,
    vram: Vec<vram::Gpu>,
    controls: Vec<Control>,
    sensors: Vec<Sensor>,
}

impl Inv {
    /// `gpus`: load NVML (it maps the NVIDIA driver library and opens the GPU). `vram`: map the
    /// BAR0 of supported NVIDIA GPUs for their memory temperature (root only).
    fn scan_with(gpus: bool, vram: bool) -> Inv {
        let chips = hwmon::chips();
        let hubs = lianli::hubs();
        let nvml = if gpus { nvml::Nvml::load() } else { None };
        let vram = if vram && unsafe { libc::geteuid() } == 0 { vram::gpus() } else { Vec::new() };
        let gpus = nvml.as_ref().map(|n| n.gpus()).unwrap_or_default();
        let mut controls = Vec::new();
        let mut sensors = Vec::new();
        for c in &chips {
            for t in c.temps() {
                sensors.push(Sensor { id: t.id.clone(), label: t.label.clone(), src: Src::File(t.input) });
            }
            for p in c.pwms() {
                let what = format!("{} pwm", c.id);
                controls.push(Control { id: p.id.clone(), what, kind: Kind::Pwm(p) });
            }
        }
        for (i, h) in hubs.iter().enumerate() {
            for ch in 1..=lianli::CHANNELS {
                controls.push(Control {
                    id: format!("{}/fan{ch}", h.id),
                    what: format!("{} channel {ch}", h.name),
                    kind: Kind::Hub { hub: i, ch },
                });
            }
        }
        for (i, g) in gpus.iter().enumerate() {
            sensors.push(Sensor { id: format!("{}/temp", g.id), label: Some("GPU".into()), src: Src::Gpu(i) });
            for f in 0..g.fans {
                controls.push(Control {
                    id: format!("{}/fan{f}", g.id),
                    what: format!("{} fan {f}", g.name),
                    kind: Kind::Gpu { gpu: i, fan: f },
                });
            }
        }
        for (i, v) in vram.iter().enumerate() {
            sensors.push(Sensor { id: format!("{}/temp", v.id), label: Some("VRAM".into()), src: Src::Vram(i, None) });
            for (m, _) in v.modules() {
                sensors.push(Sensor { id: format!("{}/module{m}", v.id), label: Some(format!("VRAM module {m}")), src: Src::Vram(i, Some(m)) });
            }
        }
        Inv { chips, hubs, nvml, gpus, vram, controls, sensors }
    }

    fn temp(&self, s: &Sensor) -> Option<f64> {
        match &s.src {
            Src::File(p) => hwmon::read_num(p).map(|m| m / 1000.0),
            Src::Gpu(i) => self.nvml.as_ref()?.temp(&self.gpus[*i]),
            Src::Vram(i, None) => self.vram[*i].hottest(),
            Src::Vram(i, Some(m)) => self.vram[*i].module(*m),
        }
    }

    /// `chip/tempN`, or `chip/<label>` (any case).
    fn sensor(&self, spec: &str) -> Option<&Sensor> {
        self.sensors.iter().find(|s| s.id == spec).or_else(|| {
            let (chip, label) = spec.split_once('/')?;
            self.sensors.iter().find(|s| {
                s.id.split_once('/').map(|(c, _)| c) == Some(chip)
                    && s.label.as_deref().map_or(false, |l| l.eq_ignore_ascii_case(label))
            })
        })
    }

    fn select(&self, spec: &str) -> Vec<usize> {
        let all = || 0..self.controls.len();
        if spec == "all" {
            return all().filter(|&i| self.writable(i)).collect();
        }
        if let Some(prefix) = spec.strip_suffix("/*") {
            return all()
                .filter(|&i| self.controls[i].id.split_once('/').map(|(c, _)| c) == Some(prefix) && self.writable(i))
                .collect();
        }
        all().filter(|&i| self.controls[i].id == spec).collect()
    }

    fn writable(&self, i: usize) -> bool {
        match &self.controls[i].kind {
            Kind::Pwm(p) => p.writable(),
            _ => true,
        }
    }

    fn pct(&self, i: usize) -> Option<f64> {
        match &self.controls[i].kind {
            Kind::Pwm(p) => p.pct(),
            Kind::Hub { .. } => None, // the hubs do not report the duty back
            Kind::Gpu { gpu, fan } => self.nvml.as_ref()?.fan_pct(&self.gpus[*gpu], *fan),
        }
    }

    fn rpm(&self, i: usize, hub_rpms: &[Option<[u32; 4]>]) -> Option<f64> {
        match &self.controls[i].kind {
            Kind::Pwm(p) => p.rpm(),
            Kind::Hub { hub, ch } => hub_rpms[*hub].map(|r| r[(*ch - 1) as usize] as f64),
            Kind::Gpu { gpu, fan } => self.nvml.as_ref()?.fan_rpm(&self.gpus[*gpu], *fan),
        }
    }

    fn mode(&self, i: usize) -> String {
        match &self.controls[i].kind {
            // Without the service: the hardware's own control (auto), or a value set directly.
            Kind::Pwm(p) => match p.mode() {
                Some(0) => "full".into(),
                Some(1) => "fixed".into(),
                Some(_) => "auto".into(),
                None => "-".into(),
            },
            Kind::Hub { .. } => "hub".into(),
            Kind::Gpu { .. } => "auto".into(),
        }
    }

    fn set(&self, i: usize, pct: f64) -> Result<(), String> {
        match &self.controls[i].kind {
            Kind::Pwm(p) => p.set(pct).map_err(|e| e.to_string()),
            Kind::Hub { hub, ch } => self.hubs[*hub].set(*ch, pct).map_err(|e| e.to_string()),
            Kind::Gpu { gpu, fan } => self.nvml.as_ref().ok_or("no NVML")?.set_fan(&self.gpus[*gpu], *fan, pct),
        }
    }

    fn auto(&self, i: usize) -> Result<(), String> {
        match &self.controls[i].kind {
            Kind::Pwm(p) => p.auto().map_err(|e| e.to_string()),
            Kind::Hub { hub, ch } => self.hubs[*hub].auto(*ch).map_err(|e| e.to_string()),
            Kind::Gpu { gpu, fan } => self.nvml.as_ref().ok_or("no NVML")?.auto_fan(&self.gpus[*gpu], *fan),
        }
    }

    /// What `restore` needs to put this control back. `known`: a duty set earlier, for
    /// controls that do not report one (the hubs; full speed when nothing is known).
    fn before(&self, i: usize, known: Option<f64>) -> Before {
        match &self.controls[i].kind {
            Kind::Pwm(p) => match p.mode() {
                Some(m) if m != 1 => Before::Mode(m),
                _ => Before::Duty(known.or_else(|| p.pct()).unwrap_or(100.0)),
            },
            Kind::Hub { .. } => Before::Duty(known.unwrap_or(100.0)),
            // A GPU reports a duty on auto too; only one set by us counts as held.
            Kind::Gpu { .. } => known.map_or(Before::Auto, Before::Duty),
        }
    }

    fn restore(&self, i: usize, b: Before) -> Result<(), String> {
        match (b, &self.controls[i].kind) {
            (Before::Duty(d), _) => self.set(i, d),
            (Before::Mode(m), Kind::Pwm(p)) => p.set_mode(m).map_err(|e| e.to_string()),
            _ => self.auto(i),
        }
    }

    fn hub_rpms(&self) -> Vec<Option<[u32; 4]>> {
        self.hubs.iter().map(|h| h.rpms()).collect()
    }
}

fn f1(v: Option<f64>, unit: &str) -> String {
    v.map(|x| format!("{x:.1}{unit}")).unwrap_or_else(|| "-".into())
}
fn f0(v: Option<f64>, unit: &str) -> String {
    v.map(|x| format!("{x:.0}{unit}")).unwrap_or_else(|| "-".into())
}

fn probe(inv: &Inv) {
    let rpms = inv.hub_rpms();
    println!("== hwmon chips");
    for c in &inv.chips {
        let (t, f, p) = (c.temps().len(), c.fans().len(), c.pwms().len());
        println!("  {:<18} {} temps, {} fans, {} pwm   {}", c.id, t, f, p, c.device);
    }
    println!("\n== USB fan hubs driven by fanctl");
    if inv.hubs.is_empty() {
        println!("  none");
    }
    for (i, h) in inv.hubs.iter().enumerate() {
        let r = rpms[i].map(|r| format!("{r:?} rpm")).unwrap_or_else(|| "rpm unreadable (root?)".into());
        println!("  {:<18} {} on {}   {}", h.id, h.name, h.node.display(), r);
    }
    println!("\n== GPUs (NVML)");
    match &inv.nvml {
        None => println!("  NVML not available"),
        Some(_) if inv.gpus.is_empty() => println!("  none"),
        Some(_) => inv.gpus.iter().for_each(|g| println!("  {:<18} {}, {} fans", g.id, g.name, g.fans)),
    }
    println!("\n== GPU memory (VRAM registers, root)");
    if inv.vram.is_empty() {
        println!("  none{}", if unsafe { libc::geteuid() } == 0 { "" } else { " (run as root)" });
    }
    for v in &inv.vram {
        println!("  {:<18} {}, {} modules", v.id, v.name, v.modules().len());
    }
    let unreached = usbscan::unreached(|v, p| v == 0x0cf2 && inv.hubs.iter().any(|_| (0xa100..=0xa105).contains(&p) || p == 0x7750));
    println!("\n== USB devices from cooling vendors nothing here controls");
    if unreached.is_empty() {
        println!("  none");
    }
    for u in unreached {
        println!("  {:04x}:{:04x} {} {}  (no fan driver here; may be LED only, or a liquidctl device)", u.vid, u.pid, u.vendor, u.product);
    }
    println!("\n== temperatures");
    for s in &inv.sensors {
        println!("  {:<22} {:<18} {}", s.id, s.label.as_deref().unwrap_or(""), f1(inv.temp(s), " C"));
    }
    println!("\n== fan controls");
    for i in 0..inv.controls.len() {
        let c = &inv.controls[i];
        let rw = if inv.writable(i) { "" } else { "  (read-only for this user)" };
        println!(
            "  {:<18} {:>8} {:>6}  {:<9} {}{}",
            c.id,
            f0(inv.rpm(i, &rpms), " rpm"),
            f0(inv.pct(i), "%"),
            inv.mode(i),
            c.what,
            rw
        );
    }
    println!("\n== tachometers without a control");
    for c in &inv.chips {
        let pwms: Vec<String> = c.pwms().iter().filter_map(|p| p.fan.clone()).map(|p| p.display().to_string()).collect();
        for f in c.fans() {
            if !pwms.contains(&f.input.display().to_string()) {
                println!("  {:<18} {:>8}  {}", f.id, f0(f.rpm(), " rpm"), f.label.as_deref().unwrap_or(""));
            }
        }
    }
}

fn status(inv: &Inv) {
    let rpms = inv.hub_rpms();
    // What the service gave the controls that do not report a duty (hub channels).
    let svc: std::collections::HashMap<String, (String, bool)> = std::fs::read_to_string(STATE)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((w.next()?.to_string(), (w.next()?.to_string(), w.next() == Some("manual"))))
        })
        .collect();
    let temps: Vec<String> = inv
        .sensors
        .iter()
        .filter(|s| s.label.is_some() || matches!(s.src, Src::Gpu(_)))
        .filter_map(|s| inv.temp(s).filter(|t| *t > 1.0 && *t < 150.0).map(|t| format!("{}={t:.1}", s.label.as_deref().unwrap_or(&s.id))))
        .collect();
    println!("{}", temps.join("  "));
    for i in 0..inv.controls.len() {
        let rpm = inv.rpm(i, &rpms);
        // An unconnected header or hub channel: no point listing it.
        if matches!(inv.controls[i].kind, Kind::Pwm(_) | Kind::Hub { .. }) && rpm == Some(0.0) {
            continue;
        }
        let id = &inv.controls[i].id;
        let from_svc = |(d, _): &(String, bool)| format!("{:.0}%", d.parse::<f64>().unwrap_or(0.0));
        // A manual value shows as set; otherwise what the hardware reports, or the service's duty.
        let pct = match svc.get(id) {
            Some(e @ (_, true)) => from_svc(e),
            e => inv.pct(i).map(|p| format!("{p:.0}%")).or_else(|| e.map(from_svc)).unwrap_or_else(|| "-".into()),
        };
        let mode = match svc.get(id) {
            Some((_, true)) => "manual".to_string(),
            Some((_, false)) => "curve".to_string(),
            None => inv.mode(i),
        };
        println!("{:<18} {:>8} {:>6}  {:<7} {}", id, f0(rpm, " rpm"), pct, mode, inv.controls[i].what);
    }
}

fn pick(inv: &Inv, spec: &str) -> Vec<usize> {
    let v = inv.select(spec);
    if v.is_empty() {
        eprintln!("fanctl: no control '{spec}' (see `fanctl probe`)");
        std::process::exit(2);
    }
    v
}

fn apply(inv: &Inv, ids: &[usize], f: impl Fn(usize) -> Result<(), String>) -> i32 {
    let mut rc = 0;
    for &i in ids {
        match f(i) {
            Ok(()) => println!("{}: ok", inv.controls[i].id),
            Err(e) => {
                eprintln!("{}: {e}", inv.controls[i].id);
                rc = 1;
            }
        }
    }
    rc
}

/// `stop`: set by Ctrl-C (or a closed terminal), which ends the test early.
fn identify(inv: &Inv, i: usize, stop: &AtomicBool) -> i32 {
    let before = inv.before(i, None);
    for (pct, secs) in [(100.0, 5), (30.0, 5)] {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if let Err(e) = inv.set(i, pct) {
            eprintln!("{}: {e}", inv.controls[i].id);
            return 1;
        }
        println!("{} at {pct:.0}% for {secs} s (listen / look)", inv.controls[i].id);
        for _ in 0..secs {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
            let rpms = inv.hub_rpms();
            println!("    {}", f0(inv.rpm(i, &rpms), " rpm"));
        }
    }
    // Never leave a fan at the low step: back to whoever drove it before, or full.
    if let Err(e) = inv.restore(i, before) {
        eprintln!("{}: {e}", inv.controls[i].id);
        return 1;
    }
    let back = match before {
        Before::Duty(d) => format!("{d:.0}%"),
        _ => "automatic control".into(),
    };
    println!("{} back to {back}", inv.controls[i].id);
    0
}

/// Where `fanctl run` says which duty it gave each control: the live view shows it for hub
/// channels, which do not report theirs.
pub const STATE: &str = "/run/fanctl.duty";

/// `<control> <duty>` per line, `manual` after the ones held from `fanctl set` or the live view.
fn publish(inv: &Inv, curves: &[(&Vec<usize>, f64)], held: &std::collections::HashMap<String, f64>, critical: bool) {
    let mut s = String::new();
    for (ids, duty) in curves {
        for &i in ids.iter().filter(|&&i| !held.contains_key(&inv.controls[i].id)) {
            s += &format!("{} {duty:.1}\n", inv.controls[i].id);
        }
    }
    for (id, &d) in held {
        s += &format!("{id} {:.1} manual\n", if critical { 100.0 } else { d });
    }
    let tmp = format!("{STATE}.tmp");
    if std::fs::write(&tmp, s).is_ok() {
        let _ = std::fs::rename(&tmp, STATE);
    }
}

/// Manual duties survive a restart and a reboot here, until `auto`.
const MANUAL: &str = "/var/lib/fanctl/manual";

fn load_manual() -> std::collections::HashMap<String, f64> {
    std::fs::read_to_string(MANUAL)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (id, d) = l.split_once(' ')?;
            Some((id.to_string(), d.trim().parse::<f64>().ok()?.clamp(0.0, 100.0)))
        })
        .collect()
}

fn save_manual(held: &std::collections::HashMap<String, f64>) {
    let mut s = String::new();
    for (id, d) in held {
        s += &format!("{id} {d:.0}\n");
    }
    let _ = std::fs::create_dir_all("/var/lib/fanctl");
    let tmp = format!("{MANUAL}.tmp");
    if std::fs::write(&tmp, s).is_ok() {
        let _ = std::fs::rename(&tmp, MANUAL);
    }
}

/// The control with this id: in the main inventory, or among the GPU fans, which the service
/// loads (NVML) only once one of them is held.
fn find<'a>(inv: &'a Inv, gpu: &'a Option<Inv>, id: &str) -> Option<(&'a Inv, usize)> {
    let at = |v: &'a Inv| v.controls.iter().position(|c| c.id == id).map(|i| (v, i));
    at(inv).or_else(|| gpu.as_ref().and_then(at))
}

/// `fanctl set` / `auto` while the service runs: it owns the fans, so it makes the change.
fn via_service(cmd: &str) -> i32 {
    match ctl::send(cmd) {
        Ok(r) => {
            println!("{r}");
            0
        }
        Err(e) => {
            eprintln!("fanctl: {e}");
            1
        }
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

/// `run` returns this when hardware it was missing has appeared: scan again and start over.
const RESCAN: i32 = -1;

/// How many of the config's controls and sensors this scan has.
fn found(inv: &Inv, cfg: &config::Config) -> usize {
    let curves = cfg.curve.iter().map(|c| {
        c.controls.iter().filter(|s| !inv.select(s).is_empty()).count() + c.sensors.iter().filter(|s| inv.sensor(s).is_some()).count()
    });
    curves.sum::<usize>() + cfg.critical.iter().filter(|c| inv.sensor(&c.sensor).is_some()).count()
}

fn wanted(cfg: &config::Config) -> usize {
    cfg.curve.iter().map(|c| c.controls.len() + c.sensors.len()).sum::<usize>() + cfg.critical.len()
}

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Ctrl-C and friends set STOP instead of killing the process, so fans can be put right first.
fn catch_signals() {
    for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(s, on_signal as libc::sighandler_t) };
    }
}

fn run(inv: &Inv, path: &str, gpus: bool, vram: bool) -> i32 {
    let cfg = match config::Config::load(path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("fanctl: {e}");
            return 2;
        }
    };
    catch_signals();
    // Resolve every curve once; a missing control or sensor is reported, not fatal.
    struct Live<'a> {
        curve: &'a config::Curve,
        controls: Vec<usize>,
        sensors: Vec<&'a Sensor>,
        duty: f64,
    }
    let mut live: Vec<Live> = Vec::new();
    for c in &cfg.curve {
        let controls: Vec<usize> = c.controls.iter().flat_map(|s| inv.select(s)).collect();
        let sensors: Vec<&Sensor> = c.sensors.iter().filter_map(|s| inv.sensor(s)).collect();
        for s in &c.sensors {
            if inv.sensor(s).is_none() {
                eprintln!("fanctl: curve '{}': no sensor '{s}'", c.name);
            }
        }
        for s in &c.controls {
            if inv.select(s).is_empty() {
                eprintln!("fanctl: curve '{}': no control '{s}'", c.name);
            }
        }
        println!("curve '{}': {} controls, {} sensors", c.name, controls.len(), sensors.len());
        live.push(Live { curve: c, controls, sensors, duty: cfg.fail_pct });
    }
    let crit: Vec<(&Sensor, f64)> = cfg
        .critical
        .iter()
        .filter_map(|c| match inv.sensor(&c.sensor) {
            Some(s) => Some((s, c.above)),
            None => {
                eprintln!("fanctl: critical: no sensor '{}'", c.sensor);
                None
            }
        })
        .collect();
    // Manual duties from `fanctl set` / the live view: the curves leave these controls alone
    // until `auto`. Critical still wins.
    let mut held = load_manual();
    if !held.is_empty() {
        println!("manual from {MANUAL}: {} controls", held.len());
    }
    let mut gpu: Option<Inv> = if !inv.gpus.is_empty() || !held.keys().any(|k| k.starts_with("nvidia")) {
        None
    } else {
        Some(Inv::scan_with(true, false))
    };
    let mut held_changed = false;
    let mut held_written: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    let sock = ctl::listen();
    let in_curve: Vec<usize> = live.iter().flat_map(|l| l.controls.iter().copied()).collect();
    let tick = Duration::from_millis(cfg.interval_ms.max(200));
    let mut last_write = Instant::now() - Duration::from_secs(3600);
    let mut written: Vec<Option<f64>> = vec![None; live.len()];
    let mut was_critical = false;
    let mut prev = Instant::now();
    // A driver that loads after the service (a USB cooler at boot) is picked up by scanning
    // again while something is missing: every 5 s for two minutes, then every minute.
    let have = found(inv, &cfg);
    let missing = have < wanted(&cfg);
    let started = Instant::now();
    let mut last_scan = Instant::now();
    while !STOP.load(Ordering::SeqCst) {
        let dt = prev.elapsed().as_secs_f64();
        prev = Instant::now();
        let every = if started.elapsed() < Duration::from_secs(120) { 5 } else { 60 };
        if missing && last_scan.elapsed() >= Duration::from_secs(every) {
            last_scan = Instant::now();
            if found(&Inv::scan_with(gpus, vram), &cfg) > have {
                println!("new hardware: scanning again");
                save_manual(&held);
                let _ = std::fs::remove_file(ctl::SOCK);
                return RESCAN;
            }
        }
        let critical = crit.iter().any(|(s, above)| inv.temp(s).map_or(true, |t| t > *above));
        if critical != was_critical {
            println!("critical {}", if critical { "on: everything to 100%" } else { "off" });
            was_critical = critical;
        }
        // Hubs forget a manual duty on a USB reset or after suspend: say it again every 30 s.
        let refresh = last_write.elapsed() > Duration::from_secs(30);
        for (id, &d) in &held {
            let want = if critical { 100.0 } else { d };
            if refresh || held_written.get(id) != Some(&want) {
                match find(inv, &gpu, id).map(|(v, i)| v.set(i, want)) {
                    Some(Err(e)) => eprintln!("{id}: {e}"),
                    None => eprintln!("{id}: not found"),
                    Some(Ok(())) => {}
                }
                held_written.insert(id.clone(), want);
            }
        }
        for (k, l) in live.iter_mut().enumerate() {
            let t = l.sensors.iter().map(|s| inv.temp(s)).try_fold(f64::MIN, |m, t| t.map(|t| m.max(t)));
            let target = match t {
                Some(t) if !l.sensors.is_empty() => l.curve.duty(t),
                _ => cfg.fail_pct,
            };
            l.duty = if target >= l.duty { target } else { (l.duty - l.curve.down_per_s * dt).max(target) };
            let want = if critical { 100.0 } else { l.duty };
            let changed = written[k].map_or(true, |w| (w - want).abs() >= 1.0);
            if changed || refresh {
                for &i in l.controls.iter().filter(|&&i| !held.contains_key(&inv.controls[i].id)) {
                    if let Err(e) = inv.set(i, want) {
                        eprintln!("{}: {e}", inv.controls[i].id);
                    }
                }
                written[k] = Some(want);
            }
        }
        publish(inv, &live.iter().map(|l| (&l.controls, if was_critical { 100.0 } else { l.duty })).collect::<Vec<_>>(), &held, was_critical);
        if refresh {
            last_write = Instant::now();
        }
        // Until the next tick: answer the socket as soon as a request comes, and apply it at once.
        let until = Instant::now() + tick;
        while Instant::now() < until && !STOP.load(Ordering::SeqCst) {
            if let Some(l) = &sock {
                ctl::serve(l, |line| {
                    let w: Vec<&str> = line.split_whitespace().collect();
                    let (cmd, spec) = match w.as_slice() {
                        [c, s, ..] => (*c, *s),
                        _ => return "error usage: set <control> <pct> | auto <control>".into(),
                    };
                    let mut ids: Vec<String> = inv.select(spec).into_iter().map(|i| inv.controls[i].id.clone()).collect();
                    if ids.is_empty() && spec.starts_with("nvidia") && inv.gpus.is_empty() {
                        let g = gpu.get_or_insert_with(|| Inv::scan_with(true, false));
                        ids = g.select(spec).into_iter().map(|i| g.controls[i].id.clone()).collect();
                    }
                    if ids.is_empty() {
                        return format!("error no control '{spec}'");
                    }
                    match (cmd, w.get(2).map(|p| p.trim_end_matches('%').parse::<f64>())) {
                        ("set", Some(Ok(p))) => {
                            let p = p.clamp(0.0, 100.0);
                            for id in &ids {
                                held.insert(id.clone(), p);
                                held_written.remove(id);
                            }
                            held_changed = true;
                            format!("ok {} at {p:.0}%", ids.len())
                        }
                        ("auto", None) => {
                            for id in &ids {
                                held.remove(id);
                                held_written.remove(id);
                                // Not in a curve: back to the hardware's own control.
                                if let Some((v, i)) = find(inv, &gpu, id) {
                                    if !(std::ptr::eq(v, inv) && in_curve.contains(&i)) {
                                        let _ = v.auto(i);
                                    }
                                }
                            }
                            // The curves write their duty again on this tick.
                            written.iter_mut().for_each(|w| *w = None);
                            held_changed = true;
                            format!("ok {} back to auto", ids.len())
                        }
                        _ => "error usage: set <control> <pct> | auto <control>".into(),
                    }
                });
            }
            if held_changed {
                save_manual(&held);
                held_changed = false;
                for (id, &d) in &held {
                    let want = if critical { 100.0 } else { d };
                    if held_written.get(id) != Some(&want) {
                        if let Some(Err(e)) = find(inv, &gpu, id).map(|(v, i)| v.set(i, want)) {
                            eprintln!("{id}: {e}");
                        }
                        held_written.insert(id.clone(), want);
                    }
                }
                publish(inv, &live.iter().map(|l| (&l.controls, if was_critical { 100.0 } else { l.duty })).collect::<Vec<_>>(), &held, was_critical);
            }
            // Wake for the next request at once; otherwise at the next tick.
            let left = until.saturating_duration_since(Instant::now());
            match &sock {
                Some(l) => ctl::wait(l, left),
                None => std::thread::sleep(left),
            }
        }
    }
    let _ = std::fs::remove_file(STATE);
    let _ = std::fs::remove_file(ctl::SOCK);
    println!("stopping: curve and manual controls to {:.0}%", cfg.fail_pct);
    for &i in &in_curve {
        let _ = inv.set(i, cfg.fail_pct);
    }
    for id in held.keys() {
        if let Some((v, i)) = find(inv, &gpu, id) {
            // A GPU's own driver curve is safe and would otherwise stay overridden.
            let _ = if matches!(v.controls[i].kind, Kind::Gpu { .. }) { v.auto(i) } else { v.set(i, cfg.fail_pct) };
        }
    }
    0
}

fn main() {
    // `fanctl probe | head`: end quietly on a closed pipe instead of panicking.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    // The service touches the GPU (NVML, VRAM registers) only when its config names it.
    let (gpus, vram) = match a.as_slice() {
        ["run"] | ["run", _] => {
            let path = a.get(1).copied().unwrap_or("/etc/fanctl.toml");
            let c = std::fs::read_to_string(path).unwrap_or_default();
            (c.contains("nvidia"), c.contains("vram"))
        }
        _ => (true, true),
    };
    let inv = Inv::scan_with(gpus, vram);
    let rc = match a.as_slice() {
        ["probe"] => {
            probe(&inv);
            0
        }
        [] if unsafe { libc::isatty(1) } == 1 => match tui::run(inv) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("fanctl: {e}");
                1
            }
        },
        ["status"] | [] => {
            status(&inv);
            0
        }
        ["set", spec, pct] if ctl::reachable() => via_service(&format!("set {spec} {pct}")),
        ["auto", spec] if ctl::reachable() => via_service(&format!("auto {spec}")),
        ["set", spec, pct] => match pct.trim_end_matches('%').parse::<f64>() {
            Ok(p) => apply(&inv, &pick(&inv, spec), |i| inv.set(i, p)),
            Err(_) => {
                eprintln!("fanctl: '{pct}' is not a percentage");
                2
            }
        },
        ["auto", spec] => apply(&inv, &pick(&inv, spec), |i| inv.auto(i)),
        ["identify", spec] => {
            let v = pick(&inv, spec);
            catch_signals();
            v.iter().take_while(|_| !STOP.load(Ordering::SeqCst)).map(|&i| identify(&inv, i, &STOP)).max().unwrap_or(0)
        }
        ["run"] | ["run", _] => {
            let path = a.get(1).copied().unwrap_or("/etc/fanctl.toml");
            let mut inv = inv;
            loop {
                match run(&inv, path, gpus, vram) {
                    RESCAN => inv = Inv::scan_with(gpus, vram),
                    rc => break rc,
                }
            }
        }
        _ => {
            println!("{USAGE}");
            if matches!(a.as_slice(), ["-h"] | ["--help"] | ["help"]) { 0 } else { 2 }
        }
    };
    std::process::exit(rc);
}

#[cfg(test)]
mod identify_tests {
    use super::*;

    #[test]
    fn automatic_fan_goes_back_to_automatic() {
        let fans = fake::Fans::new("identify-auto", &[5]);
        let inv = fans.inv();
        let before = inv.before(0, None);
        inv.set(0, 30.0).unwrap();
        inv.restore(0, before).unwrap();
        assert_eq!(fans.enable(1), "5");
    }

    #[test]
    fn interrupted_identify_hands_the_fan_back() {
        let fans = fake::Fans::new("identify-interrupted", &[5]);
        let started = Instant::now();
        assert_eq!(identify(&fans.inv(), 0, &AtomicBool::new(true)), 0);
        assert_eq!(fans.enable(1), "5");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn fixed_fan_goes_back_to_its_duty() {
        let fans = fake::Fans::new("identify-fixed", &[1]);
        let inv = fans.inv();
        let before = inv.before(0, None);
        inv.set(0, 30.0).unwrap();
        inv.restore(0, before).unwrap();
        assert_eq!((fans.enable(1), fans.duty(1)), ("1".into(), "128".into()));
    }
}
