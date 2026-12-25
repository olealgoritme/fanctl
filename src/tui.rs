//! `fanctl` with no arguments on a terminal: temperatures and every connected fan, live, with
//! keys to set duties, hand fans back to their hardware, find a fan, and stop or start the curve
//! daemon.

use super::{Before, Inv, Kind};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::symbols::Marker;
use ratatui::widgets::{Axis, Block, BorderType, Borders, Chart, Dataset, GraphType, Paragraph};
use ratatui::{Frame, Terminal};
use std::collections::{HashMap, VecDeque};
use std::process::Command;
use std::time::{Duration, Instant};

const BG: Color = Color::Rgb(13, 15, 20);
const PANEL: Color = Color::Rgb(20, 23, 31);
const EDGE: Color = Color::Rgb(52, 58, 76);
const DIM: Color = Color::Rgb(110, 118, 140);
const FG: Color = Color::Rgb(220, 225, 235);
const GREEN: Color = Color::Rgb(118, 185, 0);
const CYAN: Color = Color::Rgb(0, 200, 220);
const BLUE: Color = Color::Rgb(80, 150, 255);
const VIOLET: Color = Color::Rgb(170, 110, 255);
const AMBER: Color = Color::Rgb(255, 190, 40);
const RED: Color = Color::Rgb(255, 80, 90);
const SEL: Color = Color::Rgb(34, 38, 50);

const HEAT: [Color; 4] = [GREEN, AMBER, Color::Rgb(255, 120, 40), RED];
const COOL: [Color; 3] = [GREEN, CYAN, BLUE];
const HIST: usize = 240;

fn mix(a: Color, b: Color, t: f32) -> Color {
    let c = |c: Color| match c {
        Color::Rgb(r, g, b) => (r as f32, g as f32, b as f32),
        _ => (255.0, 255.0, 255.0),
    };
    let ((ar, ag, ab), (br, bg, bb), t) = (c(a), c(b), t.clamp(0.0, 1.0));
    Color::Rgb((ar + (br - ar) * t) as u8, (ag + (bg - ag) * t) as u8, (ab + (bb - ab) * t) as u8)
}

fn ramp(stops: &[Color], t: f32) -> Color {
    let t = t.clamp(0.0, 1.0) * (stops.len() - 1) as f32;
    let i = (t.floor() as usize).min(stops.len() - 2);
    mix(stops[i], stops[i + 1], t - i as f32)
}

fn panel<'a>(title: &'a str, accent: Color) -> Block<'a> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(EDGE))
        .style(Style::new().bg(PANEL).fg(FG))
        .title(Line::from(vec![
            Span::styled(" ◆ ", Style::new().fg(accent)),
            Span::styled(title, Style::new().fg(FG).add_modifier(Modifier::BOLD)),
            Span::raw(" "),
        ]))
}

/// A smooth bar: eighth blocks, coloured cell by cell along `stops`.
fn bar(width: u16, frac: f64, stops: &[Color]) -> Vec<Span<'static>> {
    const PART: [&str; 8] = [" ", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let w = width as usize;
    let f = frac.clamp(0.0, 1.0) * w as f64;
    let full = f.floor() as usize;
    let rem = ((f - full as f64) * 8.0) as usize;
    (0..w)
        .map(|i| {
            let c = ramp(stops, i as f32 / w.max(1) as f32);
            let s = if i < full {
                "█"
            } else if i == full && rem > 0 {
                PART[rem]
            } else {
                "·"
            };
            let fg = if i < full || (i == full && rem > 0) { c } else { EDGE };
            Span::styled(s, Style::new().fg(fg))
        })
        .collect()
}

/// One summary row: a sensor (or the hottest of a group), and where its bar tops out.
struct Row {
    name: String,
    t: Option<f64>,
    lo: f64,
    hi: f64,
}

/// (control, duty or None for auto, the service's answer)
type Reply = (String, Option<f64>, Result<String, String>);

struct Sender {
    tx: std::sync::mpsc::Sender<(String, Option<f64>)>,
    rx: std::sync::mpsc::Receiver<Reply>,
    worker: std::thread::JoinHandle<()>,
}

impl Sender {
    fn start() -> Sender {
        let (tx, jobs) = std::sync::mpsc::channel::<(String, Option<f64>)>();
        let (done, rx) = std::sync::mpsc::channel::<Reply>();
        let worker = std::thread::spawn(move || {
            for (id, pct) in jobs {
                let r = match pct {
                    Some(p) => super::ctl::send(&format!("set {id} {p:.0}")),
                    None => super::ctl::send(&format!("auto {id}")),
                };
                let _ = done.send((id, pct, r));
            }
        });
        Sender { tx, rx, worker }
    }
}

struct App {
    inv: Inv,
    sel: usize,
    /// The selected control: stays listed, and selected, when it stops or other rows change.
    keep: Option<usize>,
    all: bool,
    rows: Vec<Row>,
    rpms: Vec<Option<[u32; 4]>>,
    cpu: VecDeque<u64>,
    cool: VecDeque<u64>,
    gpu: VecDeque<u64>,
    has_cool: bool,
    has_gpu: bool,
    /// Duties fanctl set from here, for hub channels that do not report theirs.
    set: HashMap<usize, f64>,
    daemon: bool,
    root: bool,
    note: Option<(String, Color, Instant)>,
    /// Control, start, and what to go back to (None: the service's curve).
    identify: Option<(usize, Instant, Option<Before>)>,
    /// Duties the service published (super::STATE), and whether each is a manual one.
    svc: HashMap<String, (f64, bool)>,
    /// Per control, read once a second: rpm, the duty the hardware reports, pwmN_enable.
    hw: Vec<(Option<f64>, Option<f64>, Option<i64>)>,
    /// A duty chosen with the keys, sent once they have been still for a moment.
    pending: Option<(usize, f64, Instant)>,
    /// Requests to the service go through one worker thread, in order, so the screen never
    /// waits for one and the last value always arrives last.
    sender: Option<Sender>,
    tick: u64,
}

fn daemon_active() -> bool {
    Command::new("systemctl")
        .args(["is-active", "--quiet", "fanctl"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

impl App {
    fn label_temp(&self, chip: Option<&str>, label: &str) -> Option<f64> {
        self.inv
            .sensors
            .iter()
            .filter(|s| chip.map_or(true, |c| s.id.split('/').next().map_or(false, |x| x.starts_with(c))))
            .filter(|s| s.label.as_deref().map_or(false, |l| l.eq_ignore_ascii_case(label)))
            .filter_map(|s| self.inv.temp(s))
            .filter(|t| *t > 1.0 && *t < 150.0)
            .fold(None, |m: Option<f64>, t| Some(m.map_or(t, |m| m.max(t))))
    }

    fn chip_max(&self, prefix: &str) -> Option<f64> {
        self.inv
            .sensors
            .iter()
            .filter(|s| s.id.starts_with(prefix))
            .filter_map(|s| self.inv.temp(s))
            .filter(|t| *t > 1.0 && *t < 150.0)
            .fold(None, |m: Option<f64>, t| Some(m.map_or(t, |m| m.max(t))))
    }

    fn refresh(&mut self) {
        self.keep = self.visible().get(self.sel).copied();
        self.rpms = self.inv.hub_rpms();
        self.hw = (0..self.inv.controls.len())
            .map(|i| {
                let mode = match &self.inv.controls[i].kind {
                    Kind::Pwm(p) => p.mode(),
                    _ => None,
                };
                (self.inv.rpm(i, &self.rpms), self.inv.pct(i), mode)
            })
            .collect();
        let gpu = self.inv.sensors.iter().find(|s| s.id.starts_with("nvidia")).and_then(|s| self.inv.temp(s));
        let coolant = self.label_temp(None, "Coolant temp").or_else(|| self.label_temp(None, "Coolant"));
        let mut rows = vec![
            Row { name: "CPU (Tctl)".into(), t: self.label_temp(Some("k10temp"), "Tctl").or_else(|| self.label_temp(Some("coretemp"), "Package id 0")), lo: 30.0, hi: 95.0 },
            Row { name: "CPU CCD1".into(), t: self.label_temp(Some("k10temp"), "Tccd1"), lo: 30.0, hi: 95.0 },
            Row { name: "CPU CCD2".into(), t: self.label_temp(Some("k10temp"), "Tccd2"), lo: 30.0, hi: 95.0 },
            Row { name: "System RAM".into(), t: self.chip_max("spd5118").or_else(|| self.chip_max("jc42")), lo: 25.0, hi: 85.0 },
            Row { name: "CPU AIO Coolant".into(), t: coolant, lo: 25.0, hi: 50.0 },
            Row { name: "GPU Core".into(), t: gpu.or_else(|| self.label_temp(Some("amdgpu"), "edge")), lo: 30.0, hi: 90.0 },
            Row { name: "GPU vRAM".into(), t: self.label_temp(Some("vram"), "VRAM"), lo: 30.0, hi: 100.0 },
            Row { name: "VRM".into(), t: self.label_temp(None, "VRM"), lo: 30.0, hi: 110.0 },
        ];
        // One row per NVMe drive, numbered like the kernel's nvmeN, with its model.
        let mut drives: Vec<(u32, Row)> = self
            .inv
            .chips
            .iter()
            .filter_map(|c| {
                let dev = c.device.rsplit('/').next()?;
                let n: u32 = dev.strip_prefix("nvme")?.parse().ok()?;
                let model = std::fs::read_to_string(format!("/sys/class/nvme/{dev}/model")).unwrap_or_default();
                let model = model.split_whitespace().filter(|w| *w != "SSD").collect::<Vec<_>>().join(" ");
                let t = super::hwmon::read_num(&c.path.join("temp1_input")).map(|m| m / 1000.0);
                Some((n, Row { name: format!("NVMe {} {model}", n + 1), t, lo: 25.0, hi: 80.0 }))
            })
            .collect();
        drives.sort_by_key(|(n, _)| *n);
        rows.extend(drives.into_iter().map(|(_, r)| r));
        rows.retain(|r| r.t.is_some());
        self.rows = rows;
        let push = |h: &mut VecDeque<u64>, v: Option<f64>| {
            if h.len() == HIST {
                h.pop_front();
            }
            h.push_back(v.unwrap_or(0.0).max(0.0) as u64);
        };
        let cpu = self.rows.first().and_then(|r| r.t);
        let gpu_t = self.rows.iter().find(|r| r.name == "GPU Core").and_then(|r| r.t);
        self.has_cool = coolant.is_some();
        self.has_gpu = gpu_t.is_some();
        push(&mut self.cpu, cpu);
        push(&mut self.cool, coolant);
        push(&mut self.gpu, gpu_t);
        if self.tick % 4 == 0 {
            self.daemon = daemon_active();
        }
        self.svc = std::fs::read_to_string(super::STATE)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let mut w = l.split_whitespace();
                let id = w.next()?.to_string();
                let d = w.next()?.parse().ok()?;
                Some((id, (d, w.next() == Some("manual"))))
            })
            .collect();
        if let Some(row) = self.visible().iter().position(|&i| Some(i) == self.keep) {
            self.sel = row;
        }
        // identify: 4 s at 100 %, 4 s at 30 %, then back.
        if let Some((i, t0, _)) = self.identify {
            let s = t0.elapsed().as_secs_f64();
            if s >= 8.0 {
                self.end_identify();
            } else if s >= 4.0 && self.set.get(&i) != Some(&30.0) {
                let _ = self.write(i, 30.0);
            }
        }
    }

    /// Put the fan under test back: after its 8 s, or at once when quitting.
    fn end_identify(&mut self) {
        let Some((i, _, back)) = self.identify.take() else { return };
        let r = match back {
            None => self.auto(i),
            Some(Before::Duty(d)) => self.write(i, d),
            Some(b) => self.inv.restore(i, b).map(|()| {
                self.set.remove(&i);
            }),
        };
        let id = self.inv.controls[i].id.clone();
        match r {
            Ok(()) => self.say(format!("{id}: back"), GREEN),
            Err(e) => self.say(format!("{id}: {e}"), RED),
        }
    }

    fn visible(&self) -> Vec<usize> {
        (0..self.inv.controls.len())
            .filter(|&i| self.all || self.rpm(i) != Some(0.0) || self.keep == Some(i))
            .collect()
    }

    /// Move the selection to `row` of the list as shown now.
    fn select_row(&mut self, row: usize) {
        self.keep = self.visible().get(row).copied();
        // A stopped fan that was only listed for being selected leaves the list now.
        self.sel = self.visible().iter().position(|&i| Some(i) == self.keep).unwrap_or(0);
    }

    fn rpm(&self, i: usize) -> Option<f64> {
        self.hw.get(i).and_then(|h| h.0)
    }

    fn pct(&self, i: usize) -> Option<f64> {
        if let Some((p, d, _)) = self.pending {
            if p == i {
                return Some(d);
            }
        }
        let svc = if self.daemon { self.svc.get(&self.inv.controls[i].id) } else { None };
        // A manual value shows as set, not as the fan's duty while it ramps there.
        if let Some((d, true)) = svc {
            return Some(*d);
        }
        // Hubs do not report a duty: the service's, or the one set from here.
        self.hw.get(i).and_then(|h| h.1).or(svc.map(|(d, _)| *d)).or_else(|| self.set.get(&i).copied())
    }

    fn say(&mut self, s: String, c: Color) {
        self.note = Some((s, c, Instant::now()));
    }

    /// Who sets this fan now, and the colour to show it in.
    fn mode(&self, i: usize) -> (&'static str, Color) {
        if self.pending.map(|(p, _, _)| p) == Some(i) {
            return (if self.daemon { "manual" } else { "fixed" }, if self.daemon { AMBER } else { DIM });
        }
        if let (true, Some((_, manual))) = (self.daemon, self.svc.get(&self.inv.controls[i].id)) {
            return if *manual { ("manual", AMBER) } else { ("curve", GREEN) };
        }
        match &self.inv.controls[i].kind {
            Kind::Pwm(_) => match self.hw.get(i).and_then(|h| h.2) {
                Some(0) => ("full", DIM),
                Some(1) => ("fixed", DIM),
                _ => ("auto", DIM),
            },
            Kind::Hub { .. } if self.set.contains_key(&i) => ("fixed", DIM),
            Kind::Hub { .. } => ("hub", DIM),
            Kind::Gpu { .. } if self.set.contains_key(&i) => ("fixed", DIM),
            Kind::Gpu { .. } => ("auto", DIM),
        }
    }

    fn held(&self, i: usize) -> bool {
        self.daemon && self.svc.get(&self.inv.controls[i].id).map_or(false, |(_, m)| *m)
    }

    /// Who makes a change: the service while it runs (it owns the fans; its socket lets the
    /// admin group in without sudo), otherwise this process if it is root.
    fn may_write(&mut self) -> bool {
        if self.daemon && super::ctl::reachable() {
            return true;
        }
        if self.daemon {
            self.say("no access to the service: start fanctl with sudo".into(), AMBER);
            return false;
        }
        if !self.root {
            self.say("read-only: start fanctl with sudo to change fans".into(), AMBER);
            return false;
        }
        true
    }

    fn queue(&mut self, id: String, pct: Option<f64>) {
        let _ = self.sender.get_or_insert_with(Sender::start).tx.send((id, pct));
    }

    fn write(&mut self, i: usize, pct: f64) -> Result<(), String> {
        let id = self.inv.controls[i].id.clone();
        if self.daemon {
            self.queue(id.clone(), Some(pct));
        } else {
            self.inv.set(i, pct)?;
        }
        self.set.insert(i, pct);
        // Show it as manual at its new value now, not a second later when the service has
        // published it (a GPU fan on auto has no entry yet).
        if self.daemon {
            self.svc.insert(id, (pct, true));
        }
        Ok(())
    }

    fn auto(&mut self, i: usize) -> Result<(), String> {
        // The newer choice: a running identify must not write over it.
        if self.identify.map_or(false, |x| x.0 == i) {
            self.identify = None;
        }
        // A value still waiting for the keys to settle is dropped: auto is the newer choice.
        if self.pending.map(|(p, _, _)| p) == Some(i) {
            self.pending = None;
        }
        let id = self.inv.controls[i].id.clone();
        if self.daemon {
            self.queue(id.clone(), None);
        } else {
            self.inv.auto(i)?;
        }
        self.set.remove(&i);
        // A GPU fan goes back to its driver, which the service does not list; a curve fan to
        // the curve.
        if matches!(self.inv.controls[i].kind, Kind::Gpu { .. }) {
            self.svc.remove(&id);
        } else if let Some(e) = self.svc.get_mut(&id) {
            e.1 = false;
        }
        Ok(())
    }

    /// Keys change the shown duty at once; `flush` sends it when they have been still for 150 ms,
    /// so a burst of presses is one change.
    fn set_sel(&mut self, pct: f64) {
        let v = self.visible();
        let Some(&i) = v.get(self.sel) else { return };
        if !self.may_write() {
            return;
        }
        if let Some((p, _, _)) = self.pending {
            if p != i {
                self.flush(true);
            }
        }
        if self.identify.map_or(false, |x| x.0 == i) {
            self.identify = None;
        }
        let pct = pct.clamp(0.0, 100.0);
        self.pending = Some((i, pct, Instant::now()));
        self.say(format!("{} → {pct:.0}%", self.inv.controls[i].id), CYAN);
    }

    fn flush(&mut self, now: bool) {
        // Report the requests the service has answered.
        let replies: Vec<Reply> = self.sender.as_ref().map(|s| s.rx.try_iter().collect()).unwrap_or_default();
        for (id, pct, r) in replies {
            match (r, pct) {
                (Ok(_), Some(p)) => self.say(format!("{id} → {p:.0}%, kept until a (auto)"), GREEN),
                (Ok(_), None) => self.say(format!("{id}: back to the curve"), GREEN),
                (Err(e), _) => self.say(format!("{id}: {e}"), RED),
            }
        }
        let Some((i, pct, t)) = self.pending else { return };
        if !now && t.elapsed() < Duration::from_millis(150) {
            return;
        }
        self.pending = None;
        let id = self.inv.controls[i].id.clone();
        if self.daemon {
            // Shown as manual at this value from now on; the service confirms it in the background.
            self.set.insert(i, pct);
            self.svc.insert(id.clone(), (pct, true));
            self.queue(id, Some(pct));
            return;
        }
        match self.write(i, pct) {
            Ok(()) => self.say(format!("{id} → {pct:.0}%"), GREEN),
            Err(e) => self.say(format!("{id}: {e}"), RED),
        }
    }

    /// Quitting: the last value is sent, and every request has arrived, before the screen goes.
    fn finish(&mut self) {
        self.flush(true);
        self.end_identify();
        if let Some(Sender { tx, worker, .. }) = self.sender.take() {
            drop(tx);
            let _ = worker.join();
        }
    }

    fn key(&mut self, code: KeyCode, m: KeyModifiers) -> bool {
        let n = self.visible().len();
        let cur = self.visible().get(self.sel).and_then(|&i| self.pct(i)).unwrap_or(50.0);
        match code {
            KeyCode::Char('q') | KeyCode::Esc => return false,
            KeyCode::Char('c') if m.contains(KeyModifiers::CONTROL) => return false,
            KeyCode::Up | KeyCode::Char('k') => self.select_row(self.sel.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => self.select_row((self.sel + 1).min(n.saturating_sub(1))),
            KeyCode::Left | KeyCode::Char('-') => self.set_sel((cur / 5.0).round() * 5.0 - 5.0),
            KeyCode::Right | KeyCode::Char('+') => self.set_sel((cur / 5.0).round() * 5.0 + 5.0),
            KeyCode::Char('f') => self.set_sel(100.0),
            KeyCode::Char(c @ '1'..='9') => self.set_sel(f64::from(c as u8 - b'0') * 10.0),
            KeyCode::Char('0') => self.set_sel(100.0),
            KeyCode::Char('a') => {
                let v = self.visible();
                if let Some(&i) = v.get(self.sel) {
                    if self.may_write() {
                        let id = self.inv.controls[i].id.clone();
                        let to = if self.daemon { "the curve" } else { "its hardware's control" };
                        match self.auto(i) {
                            Ok(()) => self.say(format!("{id}: back to {to}"), GREEN),
                            Err(e) => self.say(format!("{id}: {e}"), RED),
                        }
                    }
                }
            }
            KeyCode::Char('i') => {
                let v = self.visible();
                if let Some(&i) = v.get(self.sel) {
                    // None: the curve had it, hand it back with auto afterwards.
                    let back = if !self.daemon {
                        Some(self.inv.before(i, self.set.get(&i).copied()))
                    } else if self.held(i) {
                        Some(Before::Duty(self.pct(i).unwrap_or(100.0)))
                    } else {
                        None
                    };
                    if self.identify.is_none() && self.may_write() && self.write(i, 100.0).is_ok() {
                        self.identify = Some((i, Instant::now(), back));
                        self.say(format!("{}: 100% then 30% — listen / look", self.inv.controls[i].id), CYAN);
                    }
                }
            }
            KeyCode::Char('d') => {
                if !self.root {
                    self.say("start fanctl with sudo to stop or start the service".into(), AMBER);
                } else {
                    let verb = if self.daemon { "stop" } else { "start" };
                    let ok = Command::new("systemctl").args([verb, "fanctl"]).status().map(|s| s.success()).unwrap_or(false);
                    self.daemon = daemon_active();
                    let msg = match (verb, ok) {
                        ("stop", true) => "service paused: its fans went to 100%, set them here".to_string(),
                        ("start", true) => "service running: the curves set the fans again".to_string(),
                        _ => format!("systemctl {verb} fanctl failed"),
                    };
                    self.say(msg, if ok { GREEN } else { RED });
                }
            }
            KeyCode::Char('h') => {
                self.all = !self.all;
                self.sel = 0;
                self.keep = None;
            }
            _ => {}
        }
        true
    }
}

fn header(f: &mut Frame, app: &App, area: Rect) {
    let shift = (app.tick as f32 * 0.05).sin() * 0.5 + 0.5;
    let title = "fanctl";
    let mut l: Vec<Span> = vec![Span::raw(" ")];
    for (i, c) in title.chars().enumerate() {
        let t = (i as f32 / title.len() as f32 + shift * 0.6) % 1.0;
        l.push(Span::styled(c.to_string(), Style::new().fg(ramp(&[GREEN, CYAN, VIOLET, GREEN], t)).bold()));
    }
    let (ds, dc) = if app.daemon { ("● service: curves active", GREEN) } else { ("○ service: off", AMBER) };
    l.push(Span::styled("   ", Style::new()));
    l.push(Span::styled(ds, Style::new().fg(dc)));
    let access = if app.daemon && super::ctl::reachable() {
        "   ←→ changes fans (kept until a)"
    } else if app.root {
        "   root: can change fans"
    } else {
        "   read-only (sudo fanctl to change)"
    };
    l.push(Span::styled(access, Style::new().fg(DIM)));
    let counts = format!(
        "   {} controls · {} sensors · {} USB hubs · {} GPUs",
        app.inv.controls.len(),
        app.inv.sensors.len(),
        app.inv.hubs.len(),
        app.inv.gpus.len()
    );
    l.push(Span::styled(counts, Style::new().fg(DIM)));
    // Narrow terminal: keep the title and the service state, drop the rest.
    let mut w = 0usize;
    l.retain(|s| {
        w += s.content.chars().count();
        w <= area.width as usize
    });
    f.render_widget(Paragraph::new(vec![Line::raw(""), Line::from(l)]).style(Style::new().bg(BG)), area);
}

fn temps(f: &mut Frame, app: &App, area: Rect) {
    let block = panel("Temperatures", AMBER);
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Name column as wide as the longest name (NVMe models), at most 32.
    let nw = app.rows.iter().map(|r| r.name.chars().count()).max().unwrap_or(15).clamp(15, 32);
    let bw = inner.width.saturating_sub(nw as u16 + 12).max(6);
    let lines: Vec<Line> = app
        .rows
        .iter()
        .map(|r| {
            let t = r.t.unwrap_or(0.0);
            let frac = (t - r.lo) / (r.hi - r.lo);
            let c = ramp(&HEAT, frac as f32);
            let mut s = vec![Span::styled(format!(" {:<nw$} ", r.name), Style::new().fg(DIM))];
            s.extend(bar(bw, frac, &HEAT));
            s.push(Span::styled(format!(" {t:>5.1} °C", ), Style::new().fg(c).bold()));
            Line::from(s)
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

fn history(f: &mut Frame, app: &App, area: Rect) {
    // CPU always; next to it the coolant, or the GPU on a machine without a liquid cooler.
    let mut charts = vec![("CPU", &app.cpu, AMBER, 30.0, 100.0)];
    if app.has_cool {
        charts.push(("CPU AIO Coolant", &app.cool, CYAN, 20.0, 50.0));
    } else if app.has_gpu {
        charts.push(("GPU", &app.gpu, VIOLET, 30.0, 90.0));
    }
    let rects = Layout::horizontal(vec![Constraint::Ratio(1, charts.len() as u32); charts.len()]).split(area);
    for ((title, data, accent, lo, hi), &rect) in charts.into_iter().zip(rects.iter()) {
        let last = data.back().copied().unwrap_or(0) as f64;
        let t = format!("{title}  {last:.0} °C");
        let n = data.len();
        // x: seconds before now (one sample a second), y: °C
        let pts: Vec<(f64, f64)> = data.iter().enumerate().map(|(i, v)| (i as f64 - (n as f64 - 1.0), *v as f64)).collect();
        let c = ramp(&HEAT, ((last - lo) / (hi - lo)) as f32);
        let ds = Dataset::default().marker(Marker::Braille).graph_type(GraphType::Line).style(Style::new().fg(c)).data(&pts);
        let span = HIST as f64 - 1.0;
        let lbl = |s: String| Span::styled(s, Style::new().fg(DIM));
        let chart = Chart::new(vec![ds])
            .block(panel(&t, accent))
            .style(Style::new().bg(PANEL))
            .x_axis(
                Axis::default()
                    .bounds([-span, 0.0])
                    .style(Style::new().fg(EDGE))
                    .labels([lbl(format!("-{}m", (span / 60.0).round())), lbl(format!("-{}m", (span / 120.0).round())), lbl("now".into())]),
            )
            .y_axis(
                Axis::default()
                    .bounds([lo, hi])
                    .style(Style::new().fg(EDGE))
                    .labels([lbl(format!("{lo:.0}°")), lbl(format!("{:.0}°", (lo + hi) / 2.0)), lbl(format!("{hi:.0}°"))]),
            );
        f.render_widget(chart, rect);
    }
}

fn fans(f: &mut Frame, app: &App, area: Rect) {
    let title = if app.all { "Fans and pumps (all channels)" } else { "Fans and pumps" };
    let block = panel(title, CYAN);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let v = app.visible();
    // id 18 + rpm 11 + mode 8 + percent 5 always; the device column (up to 34) and the bar
    // share the rest.
    let rest = (inner.width as usize).saturating_sub(18 + 11 + 8 + 5);
    let dw = if rest >= 34 + 12 { 34 } else if rest >= 24 { rest - 12 } else { 0 };
    let bw = (rest - if dw > 0 { dw + 1 } else { 0 }).clamp(4, 30) as u16;
    let mut lines = vec![Line::from(Span::styled(
        format!(" {:<16}{} {:>9}  {:<7} {:<w$}", "control", if dw > 0 { format!(" {:<dw$}", "device") } else { String::new() }, "rpm", "mode", "duty", w = bw as usize),
        Style::new().fg(DIM),
    ))];
    for (row, &i) in v.iter().enumerate() {
        let c = &app.inv.controls[i];
        let rpm = app.rpm(i);
        let pct = app.pct(i);
        let selected = row == app.sel;
        let bg = if selected { SEL } else { PANEL };
        let marker = if selected { "▸" } else { " " };
        let what: String = c.what.chars().take(dw).collect();
        let icon = match c.kind {
            Kind::Gpu { .. } => "◈",
            Kind::Hub { .. } => "◎",
            Kind::Pwm(_) if c.id.contains("x53") || c.id.contains("kraken") => "◉",
            Kind::Pwm(_) => "○",
        };
        let mut s = vec![
            Span::styled(format!("{marker}{icon} {:<14} ", c.id), Style::new().fg(if selected { CYAN } else { FG }).bg(bg).bold()),
            Span::styled(if dw > 0 { format!("{what:<dw$} ") } else { String::new() }, Style::new().fg(DIM).bg(bg)),
            Span::styled(
                format!("{:>9}  ", rpm.map(|r| format!("{r:.0} rpm")).unwrap_or_else(|| "-".into())),
                Style::new().fg(FG).bg(bg),
            ),
        ];
        let (mode, mc) = app.mode(i);
        s.push(Span::styled(format!("{mode:<7} "), Style::new().fg(mc).bg(bg)));
        s.extend(bar(bw, pct.unwrap_or(0.0) / 100.0, &COOL));
        s.push(Span::styled(
            format!(" {:>4}", pct.map(|p| format!("{p:.0}%")).unwrap_or_else(|| "-".into())),
            Style::new().fg(FG).bg(bg).bold(),
        ));
        if app.identify.map(|(x, _, _)| x) == Some(i) {
            s.push(Span::styled("  ◌ identify", Style::new().fg(CYAN).bg(bg)));
        }
        lines.push(Line::from(s));
    }
    if v.is_empty() {
        lines.push(Line::from(Span::styled(" no fan controls found", Style::new().fg(DIM))));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

fn footer(f: &mut Frame, app: &App, area: Rect) {
    let [note, keys] = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
    if let Some((s, c, t)) = &app.note {
        if t.elapsed() < Duration::from_secs(6) {
            f.render_widget(Paragraph::new(Span::styled(format!(" {s}"), Style::new().fg(*c))).style(Style::new().bg(BG)), note);
        }
    }
    let items = [
        ("↑↓", "select"),
        ("←→", "−/+5%"),
        ("1-9", "10-90%"),
        ("f", "100%"),
        ("a", "auto"),
        ("i", "identify"),
        ("d", if app.daemon { "pause service" } else { "start service" }),
        ("h", if app.all { "hide empty" } else { "show all" }),
        ("q", "quit"),
    ];
    let mut spans = Vec::new();
    let mut used = 0u16;
    for (k, label) in items {
        let (ks, ls) = (format!(" {k} "), format!(" {label} "));
        let w = (ks.chars().count() + ls.chars().count() + 1) as u16;
        if used + w > keys.width {
            break;
        }
        used += w;
        spans.push(Span::styled(ks, Style::new().fg(BG).bg(GREEN).bold()));
        spans.push(Span::styled(ls, Style::new().fg(FG).bg(SEL)));
        spans.push(Span::raw(" "));
    }
    f.render_widget(Paragraph::new(Line::from(spans)).style(Style::new().bg(BG)), keys);
}

fn draw(f: &mut Frame, app: &App) {
    let area = f.area();
    f.render_widget(Block::default().style(Style::new().bg(BG)), area);
    let rows = app.rows.len() as u16 + 2;
    let nf = app.visible().len().max(1) as u16 + 3;
    let [head, top, mid, hist, foot] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(rows),
        Constraint::Length(nf.min(area.height.saturating_sub(rows + 12))),
        Constraint::Min(5),
        Constraint::Length(2),
    ])
    .areas(area);
    header(f, app, head);
    temps(f, app, top);
    fans(f, app, mid);
    history(f, app, hist);
    footer(f, app, foot);
}

struct Guard;
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = crossterm::execute!(std::io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

pub fn run(inv: Inv) -> std::io::Result<()> {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = crossterm::execute!(std::io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
        prev(info);
    }));
    enable_raw_mode()?;
    let _g = Guard;
    crossterm::execute!(std::io::stdout(), EnterAlternateScreen)?;
    let mut term = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    let mut app = App {
        inv,
        sel: 0,
        keep: None,
        all: false,
        rows: Vec::new(),
        rpms: Vec::new(),
        cpu: VecDeque::with_capacity(HIST),
        cool: VecDeque::with_capacity(HIST),
        gpu: VecDeque::with_capacity(HIST),
        has_cool: false,
        has_gpu: false,
        set: HashMap::new(),
        daemon: daemon_active(),
        root: unsafe { libc::geteuid() } == 0,
        note: None,
        identify: None,
        svc: HashMap::new(),
        hw: Vec::new(),
        pending: None,
        sender: None,
        tick: 0,
    };
    app.refresh();
    let mut last = Instant::now();
    loop {
        term.draw(|f| draw(f, &app))?;
        app.tick = app.tick.wrapping_add(1);
        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press && !app.key(k.code, k.modifiers) {
                    app.finish();
                    break;
                }
            }
        }
        app.flush(false);
        if last.elapsed() >= Duration::from_secs(1) {
            app.refresh();
            last = Instant::now();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    /// A live view on these controls, with no service and no real hardware.
    fn app(inv: Inv) -> App {
        App {
            inv,
            sel: 0,
            keep: None,
            all: false,
            rows: Vec::new(),
            rpms: Vec::new(),
            cpu: VecDeque::new(),
            cool: VecDeque::new(),
            gpu: VecDeque::new(),
            has_cool: false,
            has_gpu: false,
            set: HashMap::new(),
            daemon: false,
            root: true,
            note: None,
            identify: None,
            svc: HashMap::new(),
            hw: Vec::new(),
            pending: None,
            sender: None,
            tick: 1,
        }
    }

    /// Three fans as ordinary files, all spinning.
    fn three_fans(name: &str) -> (std::path::PathBuf, App) {
        let dir = std::env::temp_dir().join(format!("fanctl-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in 1..=3 {
            std::fs::write(dir.join(format!("pwm{n}")), "128").unwrap();
            std::fs::write(dir.join(format!("fan{n}_input")), "900").unwrap();
        }
        let chip = crate::hwmon::Chip { id: "nct6799".into(), path: dir.clone(), device: "test".into() };
        let controls = chip.pwms().into_iter().map(|p| crate::Control { id: p.id.clone(), what: String::new(), kind: Kind::Pwm(p) }).collect();
        let inv = Inv { chips: Vec::new(), hubs: Vec::new(), nvml: None, gpus: Vec::new(), vram: Vec::new(), controls, sensors: Vec::new() };
        let mut a = app(inv);
        a.refresh();
        (dir, a)
    }

    #[test]
    fn selection_follows_its_fan() {
        let (dir, mut a) = three_fans("selection");
        a.key(KeyCode::Down, KeyModifiers::NONE);
        // The selected fan stops: it stays listed and selected.
        std::fs::write(dir.join("fan2_input"), "0").unwrap();
        a.refresh();
        assert_eq!(a.visible()[a.sel], 1);
        // A fan above it stops: the selection stays on the same fan.
        std::fs::write(dir.join("fan1_input"), "0").unwrap();
        a.refresh();
        assert_eq!(a.visible()[a.sel], 1);
        // Moving on drops the stopped fan and lands on the next one.
        a.key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!((a.visible(), a.sel), (vec![2], 0));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quitting_during_identify_hands_the_fan_back() {
        let fans = crate::fake::Fans::new("tui-quit", &[5]);
        let mut a = app(fans.inv());
        a.refresh();
        a.key(KeyCode::Char('i'), KeyModifiers::NONE);
        assert!(!a.key(KeyCode::Char('q'), KeyModifiers::NONE));
        a.finish();
        assert_eq!(fans.enable(1), "5");
    }

    #[test]
    fn a_duty_chosen_during_identify_stays() {
        let fans = crate::fake::Fans::new("tui-choose", &[5]);
        let mut a = app(fans.inv());
        a.refresh();
        a.key(KeyCode::Char('i'), KeyModifiers::NONE);
        a.key(KeyCode::Char('6'), KeyModifiers::NONE);
        a.finish();
        assert_eq!((fans.enable(1), fans.duty(1)), ("1".into(), "153".into()));
    }

    #[test]
    fn identify_hands_an_automatic_fan_back() {
        let fans = crate::fake::Fans::new("tui-identify", &[5]);
        let mut a = app(fans.inv());
        a.refresh();
        a.key(KeyCode::Char('i'), KeyModifiers::NONE);
        assert_eq!(fans.enable(1), "1");
        let (i, t0, back) = a.identify.unwrap();
        a.identify = Some((i, t0 - Duration::from_secs(9), back));
        a.refresh();
        assert_eq!(fans.enable(1), "5");
    }

    /// `cargo test -- --ignored --nocapture render`: one frame of this machine, as text.
    #[test]
    #[ignore]
    fn render() {
        let mut app = app(Inv::scan_with(true, true));
        app.daemon = daemon_active();
        app.root = false;
        app.tick = 0;
        for _ in 0..30 {
            app.refresh();
        }
        let w: u16 = std::env::var("FANCTL_TEST_W").ok().and_then(|v| v.parse().ok()).unwrap_or(150);
        let mut t = Terminal::new(TestBackend::new(w, 42)).unwrap();
        t.draw(|f| draw(f, &app)).unwrap();
        let b = t.backend().buffer();
        for y in 0..b.area.height {
            let row: String = (0..b.area.width).map(|x| b[(x, y)].symbol().to_string()).collect();
            println!("{}", row.trim_end());
        }
    }
}
