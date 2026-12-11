pub mod bloat;
pub mod ctrlc;
pub mod devhost;
pub mod display;
pub mod displaystate;
pub mod elevation;
pub mod etw;
pub mod filepick;
pub mod foreground;
pub mod gamepaths;
pub mod gameversion;
pub mod hostparts;
pub mod hwdetect;
pub mod icmp;
pub mod instance;
pub mod job;
pub mod launch;
pub mod nvapi;
pub mod nvdrs;
pub mod nvdrsstate;
pub mod nvscalingstate;
pub mod paths;
pub mod pdh;
pub mod pipe;
pub mod presentmon;
pub mod proc;
pub mod procstate;
pub mod pshell;
pub mod shellstate;
pub mod sysstate;
pub mod tray;
pub mod user;
pub mod vibrancestate;
pub mod windowframe;

/// The list of added games is one per process: tests that set it take turns.
#[cfg(test)]
pub(crate) static ADDED_GAMES_TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
