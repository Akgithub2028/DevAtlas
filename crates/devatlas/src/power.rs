use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct State {
    sampled: Option<Instant>,
    reason: &'static str,
}

impl State {
    pub fn reason(&mut self) -> &'static str {
        if self
            .sampled
            .is_none_or(|value| value.elapsed() >= Duration::from_secs(10))
        {
            self.sampled = Some(Instant::now());
            self.reason = get_reason(
                Path::new("/sys/class/power_supply"),
                Path::new("/sys/class/thermal"),
            );
        }
        self.reason
    }
}

fn get_reason(power: &Path, thermal: &Path) -> &'static str {
    for entry in fs::read_dir(power).into_iter().flatten().flatten() {
        let path = entry.path();
        if fs::read_to_string(path.join("type")).is_ok_and(|value| value.trim() == "Battery")
            && fs::read_to_string(path.join("status"))
                .is_ok_and(|value| value.trim() == "Discharging")
        {
            return "battery";
        }
    }
    for entry in fs::read_dir(thermal).into_iter().flatten().flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("thermal_zone")
            && fs::read_to_string(entry.path().join("temp"))
                .ok()
                .and_then(|value| value.trim().parse::<i64>().ok())
                .is_some_and(|temp| temp >= 85_000)
        {
            return "thermal";
        }
    }
    ""
}
