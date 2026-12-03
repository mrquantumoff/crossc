//! SSC HiFi or SSC UHQ on Galaxy Buds, by hand or automatically while audio
//! above 48 kHz plays (`crossc-cli uhq`, the tray's menu).
//!
//! Switching between the two SSC profiles renegotiates the stream without
//! restarting PipeWire, and WirePlumber keeps the last profile per device.
//! Profiles are set with `wpctl`. What was done is printed, for the terminal
//! `crossc-cli` runs in.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::graph::{
    Buds, Graph, HIFI_RATE, Objects, PROFILE_HIFI, PROFILE_UHQ, dump, graph, monitor,
};

/// `println!` that does not panic when stdout is gone: the tray calls this
/// code too, and may have been started from a terminal that has closed.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// The same for stderr.
macro_rules! complain {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

const UNIT: &str = "crossc-uhq-auto.service";

/// Hi-res audio must play this long before switching up (skips a short probe of a file).
const UP_AFTER: Duration = Duration::from_secs(1);
/// Back to HiFi after this long without hi-res audio (pauses, track gaps).
const DOWN_AFTER: Duration = Duration::from_secs(10);
/// Least time between two switches: each one renegotiates the stream.
const COOLDOWN: Duration = Duration::from_secs(5);

/// How UHQ is used from now on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode<'a> {
    /// UHQ 96 kHz.
    On,
    /// HiFi 48 kHz.
    Off,
    /// UHQ while audio above 48 kHz plays, HiFi otherwise: a systemd user
    /// service that runs `<watcher> uhq watch`. `watcher` is crossc-cli.
    Auto { watcher: &'a Path },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Hifi,
    Uhq,
}

/// When to switch in auto mode: up after hi-res audio has played for a moment,
/// down after a quiet spell, never two switches within the cooldown.
#[derive(Debug, Default)]
pub struct Auto {
    hires_since: Option<Instant>,
    quiet_since: Option<Instant>,
    last_switch: Option<Instant>,
}

impl Auto {
    pub fn decide(&mut self, now: Instant, on_uhq: bool, hires_playing: bool) -> Option<Target> {
        if hires_playing {
            self.quiet_since = None;
        } else {
            self.hires_since = None;
        }
        let since = if hires_playing {
            &mut self.hires_since
        } else {
            &mut self.quiet_since
        };
        let start = *since.get_or_insert(now);
        let cooled = self
            .last_switch
            .is_none_or(|t| now.duration_since(t) >= COOLDOWN);
        let target = match (hires_playing, on_uhq) {
            (true, false) if now.duration_since(start) >= UP_AFTER => Target::Uhq,
            (false, true) if now.duration_since(start) >= DOWN_AFTER => Target::Hifi,
            _ => return None,
        };
        if !cooled {
            return None;
        }
        self.last_switch = Some(now);
        self.hires_since = None;
        self.quiet_since = None;
        Some(target)
    }
}

fn set_profile(b: &Buds, target: Target) -> Result<(), String> {
    let (index, name) = match target {
        Target::Uhq => (b.uhq_index, PROFILE_UHQ),
        Target::Hifi => (b.hifi_index, PROFILE_HIFI),
    };
    let index = index.ok_or(format!("{} does not offer {name}", b.name))?;
    let ok = Command::new("wpctl")
        .args(["set-profile", &b.device.to_string(), &index.to_string()])
        .status()
        .map_err(|e| format!("cannot run wpctl: {e}"))?
        .success();
    if ok {
        Ok(())
    } else {
        Err(format!("wpctl could not set {name} on {}", b.name))
    }
}

fn systemctl(args: &[&str]) -> Option<String> {
    let o = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn unit_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join("systemd/user").join(UNIT))
}

fn unit_text(exe: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=crossc: SSC UHQ on Galaxy Buds while audio above 48 kHz plays\n\
         After=pipewire.service wireplumber.service\n\
         \n\
         [Service]\n\
         ExecStart={} uhq watch\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe.display()
    )
}

fn enable_auto(watcher: &Path) -> Result<(), String> {
    let path = unit_path()?;
    std::fs::create_dir_all(path.parent().unwrap())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::write(&path, unit_text(watcher)).map_err(|e| format!("{}: {e}", path.display()))?;
    systemctl(&["daemon-reload"]);
    let ok = Command::new("systemctl")
        .args(["--user", "enable", "--now", UNIT])
        .status()
        .map_err(|e| format!("cannot run systemctl: {e}"))?
        .success();
    if !ok {
        return Err(format!("systemctl --user enable --now {UNIT} failed"));
    }
    systemctl(&["restart", UNIT]);
    Ok(())
}

fn disable_auto() {
    if systemctl(&["is-enabled", UNIT]).is_some_and(|s| s == "enabled") {
        systemctl(&["disable", "--now", UNIT]);
        say!("auto mode off");
    }
    if let Ok(p) = unit_path()
        && p.exists()
    {
        let _ = std::fs::remove_file(p);
        systemctl(&["daemon-reload"]);
    }
}

fn warn_rates(g: &Graph) {
    if let Some(rates) = &g.allowed_rates
        && !rates.contains("96000")
    {
        say!(
            "note: PipeWire's default.clock.allowed-rates is {rates}, so audio above 48 kHz is resampled to \
             48 kHz before it reaches the buds. Add 96000 to it (pipewire.conf.d) for real 96 kHz."
        );
    }
}

/// Whether the auto mode's service runs.
pub fn auto_active() -> bool {
    systemctl(&["is-active", UNIT]).is_some_and(|s| s == "active")
}

/// Print which mode each pair of buds is on, and whether auto mode runs.
pub fn print_status() -> Result<(), String> {
    let g = &graph(&dump()?);
    if g.buds.is_empty() {
        say!("no Galaxy Buds with SSC connected");
    }
    for b in &g.buds {
        let mode = match &b.sink {
            Some(s) if s.uhq => "UHQ 96 kHz".to_string(),
            Some(_) => "HiFi 48 kHz".to_string(),
            None => format!(
                "not on SSC (profile {})",
                b.profile.as_deref().unwrap_or("none")
            ),
        };
        let rate = b
            .sink
            .as_ref()
            .and_then(|s| s.rate)
            .map(|r| format!(", streaming at {r} Hz"))
            .unwrap_or_default();
        let uhq = if b.uhq_index.is_some() {
            ""
        } else {
            " (UHQ not offered by these buds)"
        };
        say!("{}: {mode}{rate}{uhq}", b.name);
    }
    say!("auto mode: {}", if auto_active() { "on" } else { "off" });
    warn_rates(g);
    Ok(())
}

const RATE_RULE_FILE: &str = "51-crossc-uhq-rate.conf";

/// PipeWire changes its graph rate only while the output is idle, so with any
/// other stream already playing (a browser keeps one open) 96 kHz audio would
/// be resampled to 48 kHz and back. This rule makes the UHQ output force its
/// graph to 96 kHz whenever it runs; the HiFi output and other devices keep
/// PipeWire's normal rate choice. WirePlumber appends rule arrays from
/// config fragments, so other `monitor.bluez.rules` stay in effect.
const RATE_RULE: &str = "# Written by crossc-cli uhq: while Galaxy Buds play SSC UHQ, run the graph at 96 kHz\n\
# so 96 kHz audio reaches them without a round trip through 48 kHz.\n\
monitor.bluez.rules = [\n\
  {\n\
    matches = [ { node.name = \"~bluez_output.*\", api.bluez5.codec = \"ssc_uhq\" } ]\n\
    actions = { update-props = { node.force-rate = 96000 } }\n\
  }\n\
]\n";

fn config_dir() -> Result<PathBuf, String> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or_else(|| "neither XDG_CONFIG_HOME nor HOME is set".to_string())
}

/// Writes the rate rule; true when WirePlumber has to restart to load it.
fn ensure_rate_rule() -> Result<bool, String> {
    let path = config_dir()?
        .join("wireplumber/wireplumber.conf.d")
        .join(RATE_RULE_FILE);
    if std::fs::read_to_string(&path).is_ok_and(|t| t == RATE_RULE) {
        return Ok(false);
    }
    std::fs::create_dir_all(path.parent().unwrap())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::write(&path, RATE_RULE).map_err(|e| format!("{}: {e}", path.display()))?;
    say!("wrote {} (96 kHz graph while UHQ plays)", path.display());
    Ok(true)
}

/// Restarts WirePlumber so it reads new rules. That drops the buds' A2DP link,
/// which they do not bring back by themselves, so they are reconnected.
fn reload_wireplumber(addresses: &[String]) -> Result<(), String> {
    say!("restarting WirePlumber to load it");
    let ok = Command::new("systemctl")
        .args(["--user", "restart", "wireplumber"])
        .status()
        .map_err(|e| format!("cannot run systemctl: {e}"))?
        .success();
    if !ok {
        return Err("systemctl --user restart wireplumber failed".into());
    }
    std::thread::sleep(Duration::from_secs(2));
    for a in addresses {
        say!("reconnecting {a}");
        let _ = Command::new("bluetoothctl")
            .args(["disconnect", a])
            .stdout(Stdio::null())
            .status();
        std::thread::sleep(Duration::from_secs(2));
        let _ = Command::new("bluetoothctl")
            .args(["connect", a])
            .stdout(Stdio::null())
            .status();
    }
    Ok(())
}

/// Installs the rate rule, reloading WirePlumber and reconnecting the buds the first time.
fn prepare_rate_rule() -> Result<(), String> {
    if ensure_rate_rule()? {
        let g = graph(&dump()?);
        let addresses: Vec<String> = g.buds.iter().filter_map(|b| b.address.clone()).collect();
        reload_wireplumber(&addresses)?;
    }
    Ok(())
}

/// The graph once buds with SSC show up again, waiting up to `wait`.
fn graph_with_buds(wait: Duration) -> Result<Graph, String> {
    let until = Instant::now() + wait;
    loop {
        let g = graph(&dump()?);
        if !g.buds.is_empty() || Instant::now() >= until {
            return Ok(g);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn switch_all(target: Target) -> Result<(), String> {
    let g = graph_with_buds(Duration::from_secs(15))?;
    let mut done = 0;
    for b in &g.buds {
        if b.sink
            .as_ref()
            .is_some_and(|s| s.uhq == (target == Target::Uhq))
        {
            say!(
                "{}: already {}",
                b.name,
                if target == Target::Uhq { "UHQ" } else { "HiFi" }
            );
            done += 1;
            continue;
        }
        match set_profile(b, target) {
            Ok(()) => {
                say!(
                    "{}: {}",
                    b.name,
                    if target == Target::Uhq {
                        "UHQ 96 kHz"
                    } else {
                        "HiFi 48 kHz"
                    }
                );
                done += 1;
            }
            Err(e) => complain!("{e}"),
        }
    }
    if done == 0 {
        return Err("no Galaxy Buds with SSC connected; connect them first".into());
    }
    if target == Target::Uhq {
        warn_rates(&g);
    }
    Ok(())
}

/// Auto mode itself: follow the graph and switch, until killed.
pub fn watch() -> Result<(), String> {
    say!("watching PipeWire: UHQ while audio above {HIFI_RATE} Hz plays into Galaxy Buds on SSC");
    let mut auto: HashMap<u64, Auto> = HashMap::new();
    loop {
        let (mut child, rx) = monitor()?;
        let mut objects = Objects::default();
        loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(batch) => objects.apply(batch),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            let now = Instant::now();
            for b in objects.graph().buds {
                let Some(sink) = &b.sink else { continue };
                if b.uhq_index.is_none() {
                    continue;
                }
                if let Some(t) =
                    auto.entry(b.device)
                        .or_default()
                        .decide(now, sink.uhq, sink.hires_playing())
                {
                    match set_profile(&b, t) {
                        Ok(()) => say!(
                            "{}: {}",
                            b.name,
                            if t == Target::Uhq {
                                "audio above 48 kHz, switched to UHQ"
                            } else {
                                "back to HiFi"
                            }
                        ),
                        Err(e) => complain!("{e}"),
                    }
                }
            }
        }
        let _ = child.wait();
        say!("PipeWire went away; watching again when it is back");
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Switch every connected pair of buds to `mode`, and keep it that way.
pub fn apply(mode: Mode) -> Result<(), String> {
    match mode {
        Mode::On => {
            disable_auto();
            prepare_rate_rule()?;
            switch_all(Target::Uhq)?;
        }
        Mode::Off => {
            disable_auto();
            switch_all(Target::Hifi)?;
        }
        Mode::Auto { watcher } => {
            prepare_rate_rule()?;
            enable_auto(watcher)?;
            say!(
                "auto mode on ({UNIT}): UHQ while audio above 48 kHz plays, HiFi otherwise; \
                 `crossc-cli uhq on` or `off` turns it off"
            );
            warn_rates(&graph(&dump()?));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_switches_up_after_a_moment_and_down_after_quiet() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut a = Auto::default();
        assert_eq!(a.decide(at(0), false, true), None);
        assert_eq!(a.decide(at(500), false, true), None);
        assert_eq!(a.decide(at(1000), false, true), Some(Target::Uhq));
        // Now on UHQ: a pause shorter than DOWN_AFTER keeps it.
        assert_eq!(a.decide(at(2000), true, false), None);
        assert_eq!(a.decide(at(9000), true, true), None);
        assert_eq!(a.decide(at(10000), true, false), None);
        assert_eq!(a.decide(at(19999), true, false), None);
        assert_eq!(a.decide(at(20000), true, false), Some(Target::Hifi));
    }

    #[test]
    fn auto_respects_the_cooldown() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut a = Auto::default();
        a.decide(at(0), false, true);
        assert_eq!(a.decide(at(1000), false, true), Some(Target::Uhq));
        // Something put it back on HiFi at once; hi-res still plays.
        a.decide(at(1100), false, true);
        assert_eq!(a.decide(at(2500), false, true), None, "within the cooldown");
        assert_eq!(a.decide(at(6000), false, true), Some(Target::Uhq));
    }

    #[test]
    fn rate_rule_targets_only_the_uhq_output() {
        assert!(RATE_RULE.contains(r#"api.bluez5.codec = "ssc_uhq""#));
        assert!(RATE_RULE.contains("node.force-rate = 96000"));
        assert!(RATE_RULE.contains(r#"node.name = "~bluez_output.*""#));
    }

    #[test]
    fn unit_runs_this_program() {
        let t = unit_text(std::path::Path::new("/usr/local/bin/crossc-cli"));
        assert!(t.contains("ExecStart=/usr/local/bin/crossc-cli uhq watch"));
        assert!(t.contains("WantedBy=default.target"));
    }
}
