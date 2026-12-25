//! Fan headers made of ordinary files, for tests.

use super::{hwmon, Control, Inv, Kind};
use std::fs;
use std::path::PathBuf;

pub struct Fans {
    dir: PathBuf,
    n: usize,
}

impl Fans {
    /// One header per entry, with that pwmN_enable value, at duty 128 and 900 rpm.
    pub fn new(name: &str, enable: &[u8]) -> Fans {
        let dir = std::env::temp_dir().join(format!("fanctl-test-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for (k, e) in enable.iter().enumerate() {
            let n = k + 1;
            fs::write(dir.join(format!("pwm{n}")), "128").unwrap();
            fs::write(dir.join(format!("pwm{n}_enable")), e.to_string()).unwrap();
            fs::write(dir.join(format!("fan{n}_input")), "900").unwrap();
        }
        Fans { dir, n: enable.len() }
    }

    pub fn inv(&self) -> Inv {
        let chip = hwmon::Chip { id: "nct6799".into(), path: self.dir.clone(), device: "test".into() };
        let controls = chip
            .pwms()
            .into_iter()
            .map(|p| Control { id: p.id.clone(), what: "test pwm".into(), kind: Kind::Pwm(p) })
            .collect::<Vec<_>>();
        assert_eq!(controls.len(), self.n);
        Inv { chips: Vec::new(), hubs: Vec::new(), nvml: None, gpus: Vec::new(), vram: Vec::new(), controls, sensors: Vec::new() }
    }

    fn read(&self, f: String) -> String {
        fs::read_to_string(self.dir.join(f)).unwrap().trim().to_string()
    }

    pub fn enable(&self, n: usize) -> String {
        self.read(format!("pwm{n}_enable"))
    }

    pub fn duty(&self, n: usize) -> String {
        self.read(format!("pwm{n}"))
    }
}

impl Drop for Fans {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
