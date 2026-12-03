//! `crossc-cli uhq` (Linux only): switch Galaxy Buds between SSC HiFi and SSC
//! UHQ, by hand or automatically while audio above 48 kHz plays. The command
//! line only; what it does is in `crossc-pipewire`.

use crossc_pipewire::uhq::{self, Mode};

pub const UHQ_USAGE: &str = "uhq [status|on|off|auto|watch]   UHQ 96 kHz on Galaxy Buds: on, off (HiFi 48 kHz), or auto (UHQ while audio above 48 kHz plays)";

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum UhqCmd {
    Status,
    On,
    Off,
    Auto,
    Watch,
}

pub fn parse_uhq_args(args: &[String]) -> Result<UhqCmd, String> {
    match args {
        [] => Ok(UhqCmd::Status),
        [a] => match a.as_str() {
            "status" => Ok(UhqCmd::Status),
            "on" => Ok(UhqCmd::On),
            "off" => Ok(UhqCmd::Off),
            "auto" => Ok(UhqCmd::Auto),
            "watch" => Ok(UhqCmd::Watch),
            o => Err(format!(
                "uhq: unknown mode {o:?}; expected status, on, off, auto or watch"
            )),
        },
        _ => Err("uhq takes one argument: status, on, off, auto or watch".into()),
    }
}

pub fn run(cmd: UhqCmd) -> Result<(), String> {
    match cmd {
        UhqCmd::Status => uhq::print_status(),
        UhqCmd::On => uhq::apply(Mode::On),
        UhqCmd::Off => uhq::apply(Mode::Off),
        UhqCmd::Auto => {
            let exe =
                std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))?;
            uhq::apply(Mode::Auto { watcher: &exe })
        }
        UhqCmd::Watch => uhq::watch(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_uhq_args(&s(&[])), Ok(UhqCmd::Status));
        assert_eq!(parse_uhq_args(&s(&["auto"])), Ok(UhqCmd::Auto));
        assert!(parse_uhq_args(&s(&["maybe"])).is_err());
        assert!(parse_uhq_args(&s(&["on", "off"])).is_err());
    }
}
