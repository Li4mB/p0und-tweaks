//! Process guard: the deny list and the `AllowedTarget` capability.

use std::sync::RwLock;

use crate::game::normalized_file_name;
use thiserror::Error;

/// A process the caller wants to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessTarget {
    pub pid: u32,
    pub image: String,
}

/// A target that passed the guard. Can only be made by `authorize`.
#[derive(Debug, Clone)]
pub struct AllowedTarget {
    target: ProcessTarget,
}

impl AllowedTarget {
    pub fn pid(&self) -> u32 {
        self.target.pid
    }

    pub fn image(&self) -> &str {
        &self.target.image
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum GuardError {
    #[error("refusing to touch protected process: {0}")]
    Protected(String),
    #[error("process has no usable image name")]
    Unnamed,
}

/// File names starting with any of these are protected (lowercase, matched
/// case-insensitively against the file name without `.exe`).
const DENIED_NAME_PREFIXES: &[&str] = &[
    "fortnite",
    "valorant",
    "riot",
    "easyanticheat",
    "epicgames",
    "epicwebhelper",
    "eosoverlay",
    "vgc",
    "vgtray",
    "vgk",
    "beservice",
    "battleye",
];

/// Anything under a directory path containing these consecutive components
/// is protected (lowercase).
const DENIED_DIR_SEQUENCES: &[&[&str]] = &[
    &["riot games"],
    &["epic games", "fortnite"],
    &["epic games", "launcher"],
    &["epic online services"],
];

/// Programs and folders protected on top of the fixed lists: the games the
/// user added. Only ever added to while this program runs, so nothing can
/// take a protection away.
static ALSO_PROTECTED: RwLock<Extra> = RwLock::new(Extra {
    names: Vec::new(),
    folders: Vec::new(),
});

struct Extra {
    /// File names, lowercase, without `.exe`.
    names: Vec<String>,
    /// Folders as [`rooted`] paths.
    folders: Vec<String>,
}

/// The path from the top of its drive: lowercase, `\` separators, without
/// its drive letter (`D:`), device name (`\Device\HarddiskVolume3`, which is
/// how the process list names a drive) or `\\?\` prefix, and without a
/// trailing separator. The same folder reads the same in every form; which
/// drive it is on is deliberately not compared (it can only protect more).
fn rooted(path: &str) -> String {
    let lower = path.trim().to_lowercase().replace('/', "\\");
    let lower = lower.strip_prefix("\\\\?\\").unwrap_or(&lower);
    let bytes = lower.as_bytes();
    let rest = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        &lower[2..]
    } else if let Some(after) = lower.strip_prefix("\\device\\") {
        // Drop the volume's name; what follows starts at its top folder.
        after.find('\\').map_or("", |i| &after[i..])
    } else {
        lower
    };
    rest.trim_end_matches('\\').to_string()
}

/// Also protect the program at `exe_path` (by file name, wherever it runs
/// from) and everything in its folder. A program in the top folder of a
/// drive is protected by name only: its "folder" would be the whole drive.
/// There is no way to undo this.
pub fn protect_also(exe_path: &str) {
    let name = normalized_file_name(exe_path);
    let path = rooted(exe_path);
    let folder = path.rsplit_once('\\').map(|(folder, _)| folder.to_string());
    let mut extra = ALSO_PROTECTED.write().unwrap_or_else(|e| e.into_inner());
    if !name.is_empty() && !extra.names.contains(&name) {
        extra.names.push(name);
    }
    if let Some(folder) = folder {
        if !folder.is_empty() && !extra.folders.contains(&folder) {
            extra.folders.push(folder);
        }
    }
}

/// True if `image_or_path` is on the fixed lists: a built-in game, a
/// launcher or an anti-cheat image.
pub fn is_built_in_protected(image_or_path: &str) -> bool {
    let name = normalized_file_name(image_or_path);
    if DENIED_NAME_PREFIXES.iter().any(|p| name.starts_with(p)) {
        return true;
    }
    let lower = image_or_path.to_lowercase();
    let components: Vec<&str> = lower.split(['\\', '/']).map(str::trim).collect();
    DENIED_DIR_SEQUENCES
        .iter()
        .any(|seq| components.windows(seq.len()).any(|w| w == *seq))
}

/// True if `image_or_path` (bare name or full path, any case, `\` or `/`,
/// with or without `.exe`) is a game, launcher or anti-cheat image that this
/// program must never touch: one on the fixed lists, or a game the user
/// added and anything in its folder. An empty name is not protected, but
/// `authorize` refuses it anyway.
pub fn is_protected(image_or_path: &str) -> bool {
    if is_built_in_protected(image_or_path) {
        return true;
    }
    let name = normalized_file_name(image_or_path);
    let path = rooted(image_or_path);
    let extra = ALSO_PROTECTED.read().unwrap_or_else(|e| e.into_inner());
    extra.names.contains(&name)
        || extra.folders.iter().any(|folder| {
            path.strip_prefix(folder.as_str())
                .is_some_and(|rest| rest.starts_with('\\'))
        })
}

/// The only way to obtain an `AllowedTarget`. Fails closed: protected images
/// and images with no usable name are both refused.
pub fn authorize(t: ProcessTarget) -> Result<AllowedTarget, GuardError> {
    if is_protected(&t.image) {
        return Err(GuardError::Protected(t.image));
    }
    if normalized_file_name(&t.image).is_empty() {
        return Err(GuardError::Unnamed);
    }
    Ok(AllowedTarget { target: t })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROTECTED: &[&str] = &[
        "vgc.exe",
        "VGTRAY.EXE",
        "EasyAntiCheat_EOS.exe",
        "FortniteLauncher.exe",
        "RiotClientUx.exe",
        "EpicWebHelper.exe",
        "BEService.exe",
        r"C:\Riot Games\anything.exe",
        // Beyond the brief: variants, drivers, other deny-list prefixes, paths.
        "FortniteClient-Win64-Shipping.exe",
        "FortniteClient-Win64-Shipping_EAC.exe",
        "FortniteClient-Win64-Shipping_BE.exe",
        "VALORANT-Win64-Shipping.exe",
        "VALORANT.exe",
        "vgk",
        "vgk.sys",
        "EpicGamesLauncher.exe",
        "BattlEye.exe",
        "BEService_x64.exe",
        "riotclientservices",
        "  vgc.exe  ",
        "C:/RIOT GAMES/VALORANT/live/x.exe",
        "c:/program files/epic games/fortnite/FortniteGame/Binaries/Win64/x.exe",
        r"C:\Program Files\Epic Games\Fortnite\FortniteGame\Binaries\Win64\x.exe",
        r"D:\Epic Games\Fortnite",
        r"C:\Riot Games",
        // Epic launcher and online services (overlay, EOS) folders.
        "EOSOverlayRenderer-Win64-Shipping.exe",
        "eosoverlay.exe",
        r"C:\Program Files\Epic Games\Launcher\x.exe",
        r"C:\Program Files (x86)\Epic Games\Launcher\Portal\Binaries\Win64\x.exe",
        r"C:\Program Files (x86)\Epic Online Services\EOSOverlay\x.exe",
        "c:/program files/epic online services/anything.exe",
    ];

    const NOT_PROTECTED: &[&str] = &[
        "Code.exe",
        "node.exe",
        "git.exe",
        "cargo.exe",
        "notriot.exe",
        "mycode.exe",
        "svchost.exe",
        r"C:\Program Files\Epic Games Tools\x.exe",
        r"C:\Program Files\Epic Games\Store\x.exe",
        r"C:\Program Files\Epic Online Services Tools\x.exe",
        r"C:\Users\me\riot games backup\x.exe",
        r"C:\dev\fortnite-notes\node.exe",
        r"C:\Users\me\valorant\node.exe",
        "",
        "   ",
    ];

    #[test]
    fn protected_names_are_protected() {
        for n in PROTECTED {
            assert!(is_protected(n), "{n:?} should be protected");
        }
    }

    #[test]
    fn ordinary_names_are_not_protected() {
        for n in NOT_PROTECTED {
            assert!(!is_protected(n), "{n:?} should not be protected");
        }
    }

    #[test]
    fn authorize_rejects_every_protected_name() {
        for (i, n) in PROTECTED.iter().enumerate() {
            let r = authorize(ProcessTarget {
                pid: i as u32 + 1,
                image: n.to_string(),
            });
            assert_eq!(
                r.unwrap_err(),
                GuardError::Protected(n.to_string()),
                "{n:?}"
            );
        }
    }

    #[test]
    fn authorize_allows_ordinary_process_and_exposes_fields() {
        let a = authorize(ProcessTarget {
            pid: 4242,
            image: "node.exe".into(),
        })
        .unwrap();
        assert_eq!(a.pid(), 4242);
        assert_eq!(a.image(), "node.exe");
    }

    #[test]
    fn authorize_fails_closed_on_unnamed() {
        for n in ["", " ", "\t\r\n", ".exe", r"C:\", r"C:\dir\", "/"] {
            let r = authorize(ProcessTarget {
                pid: 7,
                image: n.to_string(),
            });
            assert_eq!(r.unwrap_err(), GuardError::Unnamed, "{n:?}");
        }
    }
}
