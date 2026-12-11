//! Per-process dev settings as plain data: the journal identity of one
//! process instance ([`ProcKey`]), the settings dev mode changes
//! ([`ProcSettings`]), their one-line text forms, and the pure rules the
//! controller and the Windows backend share.
//!
//! Nothing here touches the operating system. The numeric codes are the
//! Win32 values (`GetPriorityClass`, `IO_PRIORITY_HINT`, `MEMORY_PRIORITY_*`);
//! `p0und-win` pins them against the `windows` crate constants in its unit
//! tests.
//!
//! Inheritance (important for reversibility): priority class, affinity, I/O
//! priority and memory priority are all INHERITED by processes a demoted
//! process creates afterwards. A child's own read-back is then already the
//! demoted state, so the controller journals the nearest confined
//! ancestor's ORIGINAL for it when [`ProcSettings::looks_like_profile`] says
//! the read-back was inherited.

use std::io;

use serde::{Deserialize, Serialize};

use crate::devmode::{DevLimits, PriorityClass};
use crate::state::StateKey;

/// `GetPriorityClass` codes.
pub const IDLE_PRIORITY_CLASS: u32 = 0x40;
pub const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x4000;
pub const NORMAL_PRIORITY_CLASS: u32 = 0x20;
pub const ABOVE_NORMAL_PRIORITY_CLASS: u32 = 0x8000;
pub const HIGH_PRIORITY_CLASS: u32 = 0x80;

/// `IO_PRIORITY_HINT` low (one step below normal; not "very low", which is
/// meant for background work and can stall builds).
pub const IO_PRIORITY_LOW: u32 = 1;
/// Highest I/O hint ever written: raising above normal needs a privilege and
/// is never something dev mode does.
pub const IO_PRIORITY_NORMAL: u32 = 2;
/// `MEMORY_PRIORITY_LOW`.
pub const MEMORY_PRIORITY_LOW: u32 = 2;
/// Memory priority range (very low 1 ... normal 5).
pub const MEMORY_PRIORITY_RANGE: std::ops::RangeInclusive<u32> = 1..=5;

/// Longest text [`ProcKey::from_text`] and [`ProcSettings::from_text`]
/// accept, in bytes. Real values are far shorter; anything longer is not
/// ours.
pub const MAX_TEXT_LEN: usize = 4096;

/// `GetPriorityClass` code for a [`PriorityClass`].
pub fn priority_class_code(c: PriorityClass) -> u32 {
    match c {
        PriorityClass::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
        PriorityClass::Idle => IDLE_PRIORITY_CLASS,
    }
}

/// Scheduling level of a priority class code, lowest first: idle 0, below
/// normal 1, normal 2, above normal 3, high 4. `None` for anything else
/// (realtime, unknown), which is never restorable either.
pub fn class_rank(code: u32) -> Option<u8> {
    match code {
        IDLE_PRIORITY_CLASS => Some(0),
        BELOW_NORMAL_PRIORITY_CLASS => Some(1),
        NORMAL_PRIORITY_CLASS => Some(2),
        ABOVE_NORMAL_PRIORITY_CLASS => Some(3),
        HIGH_PRIORITY_CLASS => Some(4),
        _ => None,
    }
}

/// One process instance, for the journal: pid, creation time (64-bit
/// FILETIME) and image name. Pid plus creation time is unique; a reused pid
/// has a different creation time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcKey {
    pub pid: u32,
    pub created: u64,
    pub image: String,
}

impl ProcKey {
    /// One-line text for the journal (JSON).
    pub fn to_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Parse [`ProcKey::to_text`] output; `None` on anything else, on
    /// unknown fields, and on text longer than [`MAX_TEXT_LEN`] bytes.
    pub fn from_text(text: &str) -> Option<ProcKey> {
        if text.len() > MAX_TEXT_LEN {
            return None;
        }
        serde_json::from_str(text).ok()
    }

    /// The system-state key addressing this instance's settings.
    pub fn state_key(&self) -> StateKey {
        StateKey::ProcSettings {
            pid: self.pid,
            created: self.created,
            image: self.image.clone(),
        }
    }

    /// The instance a [`StateKey::ProcSettings`] addresses; `None` for any
    /// other key.
    pub fn from_state_key(k: &StateKey) -> Option<ProcKey> {
        match k {
            StateKey::ProcSettings {
                pid,
                created,
                image,
            } => Some(ProcKey {
                pid: *pid,
                created: *created,
                image: image.clone(),
            }),
            _ => None,
        }
    }
}

/// A process's own scheduling settings, as read before dev mode changes
/// them. Serializable so the controller can journal it as text and restore
/// it after a crash. `None` means "could not be read"; dev mode then leaves
/// that setting alone too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcSettings {
    /// `GetPriorityClass` value (0x20 normal, 0x4000 below normal, ...).
    pub priority_class: u32,
    /// Process affinity mask (within the process's processor group).
    pub affinity: u64,
    /// I/O priority hint (0 very low, 1 low, 2 normal).
    pub io_priority: Option<u32>,
    /// Memory priority (1 very low ... 5 normal).
    pub memory_priority: Option<u32>,
}

impl ProcSettings {
    /// One-line text for the journal (JSON).
    pub fn to_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Parse [`ProcSettings::to_text`] output; `None` on anything else, on
    /// unknown fields, and on text longer than [`MAX_TEXT_LEN`] bytes.
    pub fn from_text(text: &str) -> Option<ProcSettings> {
        if text.len() > MAX_TEXT_LEN {
            return None;
        }
        serde_json::from_str(text).ok()
    }

    /// The settings dev mode writes for a process whose original is
    /// `original`: affinity `mask` (already the effective mask, see
    /// [`effective_mask`]); the profile's priority class unless the original
    /// is already lower (idle stays idle); and, when `l` asks, I/O and
    /// memory priority lowered to the profile level but never raised (a
    /// very-low I/O hint 0 or memory priority 1 is kept). A priority whose
    /// original is `None` (unreadable, so it could never be restored) stays
    /// `None`, i.e. it is never changed.
    pub fn demoted(original: &ProcSettings, l: &DevLimits, mask: u64) -> ProcSettings {
        let lower = |orig: Option<u32>, wanted: bool, low: u32| match orig {
            Some(o) if wanted => Some(o.min(low)),
            other => other,
        };
        let profile_class = priority_class_code(l.priority);
        let priority_class = match (
            class_rank(original.priority_class),
            class_rank(profile_class),
        ) {
            (Some(o), Some(p)) if o < p => original.priority_class,
            _ => profile_class,
        };
        ProcSettings {
            priority_class,
            affinity: mask,
            io_priority: lower(original.io_priority, l.io_priority_low, IO_PRIORITY_LOW),
            memory_priority: lower(
                original.memory_priority,
                l.memory_priority_low,
                MEMORY_PRIORITY_LOW,
            ),
        }
    }

    /// True if these settings look like the dev profile `l` was applied
    /// (typically inherited from a demoted parent). Precisely, ALL of:
    ///
    /// 1. `priority_class` equals the profile's class (below normal 0x4000
    ///    or idle 0x40);
    /// 2. `affinity` is non-zero and a subset of `l.affinity_mask` (a
    ///    process's affinity always lies within its allowed mask, so this is
    ///    the same as a subset of the profile mask intersected with the
    ///    allowed mask);
    /// 3. if the profile lowers I/O or memory priority, at least one of the
    ///    lowered settings is at or below the profile's level: I/O hint
    ///    `Some(h)` with `h <= 1` (when `l.io_priority_low`), or memory
    ///    priority `Some(m)` with `m <= 2` (when `l.memory_priority_low`).
    ///    If the profile lowers neither, this clause holds.
    ///
    /// It is a heuristic. A false positive (a process that is genuinely
    /// below normal on those processors with lowered I/O or memory priority,
    /// first seen while dev mode is active) is journalled with its confined
    /// ancestor's original and is RAISED to that original on restore; that
    /// errs toward undoing the demotion. The clauses weaken together: when
    /// the effective mask passed in `l.affinity_mask` equals the process's
    /// full allowed mask (a single allowed processor, or a configured mask
    /// covering them all), clause 2 holds for every process, so clause 3
    /// (with clause 1) is all that tells an inherited demotion apart; with a
    /// profile that lowers neither I/O nor memory, clause 3 holds trivially
    /// as well and only the priority class is left. Conversely, when the
    /// ancestor's I/O and memory priority could not be read (both `None`),
    /// they were not lowered, so a child that inherited the rest fails
    /// clause 3 (false negative) and journals its own, already-demoted
    /// read-back.
    pub fn looks_like_profile(&self, l: &DevLimits) -> bool {
        let class = self.priority_class == priority_class_code(l.priority);
        let affinity = self.affinity != 0 && self.affinity & !l.affinity_mask == 0;
        let lowered = if l.io_priority_low || l.memory_priority_low {
            (l.io_priority_low && self.io_priority.is_some_and(|h| h <= IO_PRIORITY_LOW))
                || (l.memory_priority_low
                    && self
                        .memory_priority
                        .is_some_and(|m| m <= MEMORY_PRIORITY_LOW))
        } else {
            true
        };
        class && affinity && lowered
    }
}

/// The affinity dev mode applies, given the configured mask and the
/// processors the process may use (`allowed`, from its own processor
/// group):
///
/// - `None` when `allowed == 0` (unknown, or a multi-group machine where the
///   query reports nothing): fail safe, change nothing.
/// - `configured & allowed` when that is non-empty and `configured` is a
///   mask someone chose (not the default).
/// - Otherwise the highest `max(1, ceil(popcount(allowed) / 4))` processors
///   of `allowed`, so the default `0xF000` still means "the last quarter" on
///   a machine with 12 or fewer logical processors. This never takes every
///   allowed processor when more than one is allowed.
pub fn effective_mask(configured: u64, allowed: u64) -> Option<u64> {
    if allowed == 0 {
        return None;
    }
    // The default is not a set of processors anyone chose: it stands for
    // "the last quarter", whatever the PC has. (Taken literally, bits 12 to
    // 15 are the right ones only on a 16-thread PC.)
    let both = configured & allowed;
    if both != 0 && configured != crate::devmode::DEFAULT_AFFINITY_MASK {
        return Some(both);
    }
    let n = allowed.count_ones();
    let mut want = n.div_ceil(4).max(1);
    if n > 1 {
        want = want.min(n - 1);
    }
    // Take set bits of `allowed` from the top until `want` are collected.
    let mut mask = 0u64;
    let mut rest = allowed;
    for _ in 0..want {
        let top = 63 - rest.leading_zeros();
        mask |= 1u64 << top;
        rest &= !(1u64 << top);
    }
    Some(mask)
}

/// Check settings (possibly read back from a journal) before restoring any
/// of them: a priority class of at most normal (idle, below normal, normal;
/// never above normal, high or realtime, so a tampered journal cannot make
/// the elevated agent raise a process), a non-empty
/// affinity, I/O priority at most normal, memory priority 1..=5. Returns the
/// priority class code to set. `InvalidData` otherwise.
pub fn check_restorable(s: &ProcSettings) -> io::Result<u32> {
    let bad = |why: String| Err(io::Error::new(io::ErrorKind::InvalidData, why));
    let class = [
        IDLE_PRIORITY_CLASS,
        BELOW_NORMAL_PRIORITY_CLASS,
        NORMAL_PRIORITY_CLASS,
    ]
    .into_iter()
    .find(|c| *c == s.priority_class);
    let Some(class) = class else {
        return bad(format!(
            "priority class {:#x} is not restorable",
            s.priority_class
        ));
    };
    if s.affinity == 0 {
        return bad("affinity 0 is not restorable".into());
    }
    if let Some(hint) = s.io_priority {
        if hint > IO_PRIORITY_NORMAL {
            return bad(format!("I/O priority {hint} is not restorable"));
        }
    }
    if let Some(m) = s.memory_priority {
        if !MEMORY_PRIORITY_RANGE.contains(&m) {
            return bad(format!("memory priority {m} is not restorable"));
        }
    }
    Ok(class)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(class: u32, io: Option<u32>, mem: Option<u32>) -> ProcSettings {
        ProcSettings {
            priority_class: class,
            affinity: 0xFFFF,
            io_priority: io,
            memory_priority: mem,
        }
    }

    #[test]
    fn restorable_settings_are_validated_before_anything_is_written() {
        for class in [0x20, 0x40, 0x4000] {
            assert_eq!(
                check_restorable(&settings(class, Some(2), Some(5))).unwrap(),
                class
            );
        }
        assert!(check_restorable(&settings(0x20, None, None)).is_ok());
        assert!(check_restorable(&settings(0x20, Some(0), Some(1))).is_ok());
        // Realtime, unknown classes, raised I/O and out-of-range memory
        // priority are never "restored".
        for bad in [
            settings(0x80, Some(2), Some(5)),
            settings(0x8000, Some(2), Some(5)),
            settings(0x100, Some(2), Some(5)),
            settings(0, Some(2), Some(5)),
            settings(0x21, Some(2), Some(5)),
            settings(0x20, Some(3), Some(5)),
            settings(0x20, Some(2), Some(0)),
            settings(0x20, Some(2), Some(6)),
            ProcSettings {
                affinity: 0,
                ..settings(0x20, None, None)
            },
        ] {
            let e = check_restorable(&bad).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{bad:?}");
        }
    }

    #[test]
    fn journal_text_round_trips_and_garbage_is_none() {
        for s in [
            settings(0x4000, None, Some(5)),
            settings(0x20, Some(2), None),
            ProcSettings {
                affinity: u64::MAX,
                ..settings(0x80, Some(0), Some(1))
            },
        ] {
            assert_eq!(ProcSettings::from_text(&s.to_text()), Some(s.clone()));
            assert!(!s.to_text().contains('\n'));
        }
        for image in [
            "node.exe",
            "Code - Insiders.exe",
            "weird \"quoted\" name.exe",
            r"back\slash.exe",
            "ünïcødé 名前.exe",
            "line\nbreak.exe",
            "",
        ] {
            let k = ProcKey {
                pid: 4242,
                created: 0x01DB_1234_5678_9ABC,
                image: image.into(),
            };
            let text = k.to_text();
            assert!(!text.contains('\n'), "{text}");
            assert_eq!(ProcKey::from_text(&text), Some(k));
        }
        for garbage in ["", "{", "null", "{\"pid\":1}", "[1,2,3]", "pid=1 created=2"] {
            assert_eq!(ProcKey::from_text(garbage), None, "{garbage}");
            assert_eq!(ProcSettings::from_text(garbage), None, "{garbage}");
        }
    }

    #[test]
    fn from_text_rejects_unknown_fields() {
        let s = settings(0x20, Some(2), Some(5)).to_text();
        let extra = format!("{},\"extra\":1}}", &s[..s.len() - 1]);
        assert_eq!(ProcSettings::from_text(&extra), None, "{extra}");
        let k = ProcKey {
            pid: 1,
            created: 2,
            image: "node.exe".into(),
        }
        .to_text();
        let extra = format!("{},\"t\":\"x\"}}", &k[..k.len() - 1]);
        assert_eq!(ProcKey::from_text(&extra), None, "{extra}");
    }

    #[test]
    fn from_text_rejects_text_longer_than_the_cap() {
        // Longest accepted: exactly MAX_TEXT_LEN bytes, padded with
        // whitespace (valid JSON).
        let s = settings(0x20, Some(2), Some(5)).to_text();
        let at_cap = format!("{s}{}", " ".repeat(MAX_TEXT_LEN - s.len()));
        assert_eq!(at_cap.len(), MAX_TEXT_LEN);
        assert!(ProcSettings::from_text(&at_cap).is_some());
        assert_eq!(ProcSettings::from_text(&format!("{at_cap} ")), None);

        let short = ProcKey {
            pid: 1,
            created: 2,
            image: String::new(),
        }
        .to_text();
        let fill = MAX_TEXT_LEN - short.len();
        let at_cap = ProcKey {
            pid: 1,
            created: 2,
            image: "x".repeat(fill),
        };
        assert_eq!(at_cap.to_text().len(), MAX_TEXT_LEN);
        assert_eq!(ProcKey::from_text(&at_cap.to_text()), Some(at_cap));
        let over = ProcKey {
            pid: 1,
            created: 2,
            image: "x".repeat(fill + 1),
        };
        assert_eq!(ProcKey::from_text(&over.to_text()), None);
    }

    #[test]
    fn proc_key_and_state_key_convert_both_ways() {
        let k = ProcKey {
            pid: 7,
            created: 99,
            image: "node.exe".into(),
        };
        let sk = k.state_key();
        assert_eq!(
            sk,
            StateKey::ProcSettings {
                pid: 7,
                created: 99,
                image: "node.exe".into()
            }
        );
        assert_eq!(ProcKey::from_state_key(&sk), Some(k));
        assert_eq!(ProcKey::from_state_key(&StateKey::ActivePowerScheme), None);
    }

    fn profile() -> DevLimits {
        DevLimits {
            affinity_mask: 0xF000,
            priority: PriorityClass::BelowNormal,
            cpu_cap_percent: None,
            net_cap_bytes_per_sec: None,
            io_priority_low: true,
            memory_priority_low: true,
        }
    }

    #[test]
    fn looks_like_profile_definition() {
        let l = profile();
        let inherited = ProcSettings {
            priority_class: 0x4000,
            affinity: 0x3000,
            io_priority: Some(1),
            memory_priority: Some(2),
        };
        assert!(inherited.looks_like_profile(&l));
        // One lowered setting is enough.
        assert!(ProcSettings {
            io_priority: Some(2),
            ..inherited.clone()
        }
        .looks_like_profile(&l));
        assert!(ProcSettings {
            memory_priority: None,
            ..inherited.clone()
        }
        .looks_like_profile(&l));
        for not in [
            // Normal class.
            ProcSettings {
                priority_class: 0x20,
                ..inherited.clone()
            },
            // Idle, but the profile is below normal.
            ProcSettings {
                priority_class: 0x40,
                ..inherited.clone()
            },
            // Affinity outside the profile mask.
            ProcSettings {
                affinity: 0xFFFF,
                ..inherited.clone()
            },
            ProcSettings {
                affinity: 0,
                ..inherited.clone()
            },
            // Neither I/O nor memory lowered.
            ProcSettings {
                io_priority: Some(2),
                memory_priority: Some(5),
                ..inherited.clone()
            },
            ProcSettings {
                io_priority: None,
                memory_priority: None,
                ..inherited.clone()
            },
        ] {
            assert!(!not.looks_like_profile(&l), "{not:?}");
        }
        // A profile that lowers neither only needs class and affinity.
        let plain = DevLimits {
            io_priority_low: false,
            memory_priority_low: false,
            ..profile()
        };
        assert!(ProcSettings {
            io_priority: Some(2),
            memory_priority: Some(5),
            ..inherited.clone()
        }
        .looks_like_profile(&plain));
        // Idle profile.
        let idle = DevLimits {
            priority: PriorityClass::Idle,
            ..profile()
        };
        assert!(ProcSettings {
            priority_class: 0x40,
            ..inherited
        }
        .looks_like_profile(&idle));
    }

    #[test]
    fn priority_class_codes() {
        assert_eq!(priority_class_code(PriorityClass::BelowNormal), 0x4000);
        assert_eq!(priority_class_code(PriorityClass::Idle), 0x40);
    }

    // ---- demoted ----

    #[test]
    fn demoted_sets_class_mask_and_lowered_priorities() {
        let original = settings(0x20, Some(2), Some(5));
        let d = ProcSettings::demoted(&original, &profile(), 0x3000);
        assert_eq!(
            d,
            ProcSettings {
                priority_class: 0x4000,
                affinity: 0x3000,
                io_priority: Some(1),
                memory_priority: Some(2),
            }
        );
        assert!(d.looks_like_profile(&DevLimits {
            affinity_mask: 0x3000,
            ..profile()
        }));

        let idle_plain = DevLimits {
            priority: PriorityClass::Idle,
            io_priority_low: false,
            memory_priority_low: false,
            ..profile()
        };
        let d = ProcSettings::demoted(&original, &idle_plain, 0x1);
        assert_eq!(
            d,
            ProcSettings {
                priority_class: 0x40,
                affinity: 0x1,
                io_priority: Some(2),
                memory_priority: Some(5),
            }
        );
    }

    #[test]
    fn demoted_never_raises_any_setting() {
        let below = profile(); // BelowNormal, I/O 1, memory 2
        let idle = DevLimits {
            priority: PriorityClass::Idle,
            ..profile()
        };
        let s = |class: u32, io: Option<u32>, mem: Option<u32>| ProcSettings {
            priority_class: class,
            affinity: 0xFFFF,
            io_priority: io,
            memory_priority: mem,
        };
        // (original, limits, expected class, io, memory)
        type Row<'a> = (ProcSettings, &'a DevLimits, u32, Option<u32>, Option<u32>);
        let table: &[Row] = &[
            (s(0x20, Some(2), Some(5)), &below, 0x4000, Some(1), Some(2)),
            (s(0x80, Some(2), Some(5)), &below, 0x4000, Some(1), Some(2)),
            (s(0x8000, Some(2), Some(5)), &idle, 0x40, Some(1), Some(2)),
            // Very low I/O stays very low; memory 1 stays 1.
            (s(0x20, Some(0), Some(1)), &below, 0x4000, Some(0), Some(1)),
            // Idle stays idle (never raised to below normal).
            (s(0x40, Some(2), Some(5)), &below, 0x40, Some(1), Some(2)),
            (s(0x40, Some(1), Some(2)), &idle, 0x40, Some(1), Some(2)),
            // Below normal under an idle profile goes to idle.
            (s(0x4000, Some(2), Some(5)), &idle, 0x40, Some(1), Some(2)),
        ];
        for (orig, l, class, io, mem) in table {
            let d = ProcSettings::demoted(orig, l, 0xF000);
            assert_eq!(d.priority_class, *class, "{orig:?}");
            assert_eq!(d.io_priority, *io, "{orig:?}");
            assert_eq!(d.memory_priority, *mem, "{orig:?}");
            assert_eq!(d.affinity, 0xF000);
            assert!(class_rank(d.priority_class) <= class_rank(orig.priority_class));
        }
        // A profile that lowers neither keeps the originals.
        let plain = DevLimits {
            io_priority_low: false,
            memory_priority_low: false,
            ..profile()
        };
        let d = ProcSettings::demoted(&s(0x20, Some(0), Some(1)), &plain, 0x1);
        assert_eq!((d.io_priority, d.memory_priority), (Some(0), Some(1)));
    }

    #[test]
    fn class_rank_orders_by_scheduling_level() {
        let order = [0x40, 0x4000, 0x20, 0x8000, 0x80];
        for w in order.windows(2) {
            assert!(class_rank(w[0]) < class_rank(w[1]), "{w:?}");
        }
        assert_eq!(class_rank(0x100), None, "realtime is unranked");
        assert_eq!(class_rank(0), None);
    }

    #[test]
    fn demoted_never_sets_a_priority_whose_original_is_unknown() {
        // Task 18 rule: a value that could not be read (and so cannot be
        // journalled or restored) is never changed.
        let original = settings(0x20, None, None);
        let d = ProcSettings::demoted(&original, &profile(), 0xF000);
        assert_eq!(d.io_priority, None);
        assert_eq!(d.memory_priority, None);
        let original = settings(0x20, Some(2), None);
        let d = ProcSettings::demoted(&original, &profile(), 0xF000);
        assert_eq!(d.io_priority, Some(1));
        assert_eq!(d.memory_priority, None);
    }

    // ---- effective_mask ----

    #[test]
    fn effective_mask_table() {
        let table: &[(&str, u64, u64, Option<u64>)] = &[
            // 16 threads: the default intersects.
            ("16 LP default", 0xF000, 0xFFFF, Some(0xF000)),
            // 8 threads: no intersection; highest ceil(8/4)=2.
            ("8 LP default", 0xF000, 0xFF, Some(0xC0)),
            // 12 threads: highest ceil(12/4)=3.
            ("12 LP default", 0xF000, 0xFFF, Some(0xE00)),
            // 14 threads: the default is "the last quarter", here 4 of 14,
            // not the 2 that happen to overlap bits 12 to 15.
            ("14 LP default", 0xF000, 0x3FFF, Some(0x3C00)),
            // More than 16 threads: still the last quarter, not bits 12 to
            // 15 (which on such a PC are ordinary cores in the middle).
            ("20 LP default", 0xF000, 0xF_FFFF, Some(0xF_8000)),
            ("32 LP default", 0xF000, 0xFFFF_FFFF, Some(0xFF00_0000)),
            // A mask someone chose is used as it is.
            ("chosen, 32 LP", 0x0F, 0xFFFF_FFFF, Some(0x0F)),
            ("chosen, partial", 0xFF00, 0x3FFF, Some(0x3F00)),
            ("partial sparse", 0xF0F0, 0x00FF, Some(0x00F0)),
            // Sparse allowed mask, no intersection: 6 set bits -> 2 highest.
            ("sparse", 0xF000, 0b1010_1010_1010, Some(0b1010_0000_0000)),
            // Single LP: it is all there is.
            ("single LP", 0xF000, 0x1, Some(0x1)),
            ("single high LP", 0xF000, 0x10, Some(0x10)),
            // Two LPs, no intersection: one, never both.
            ("two LPs", 0xF000, 0x3, Some(0x2)),
            ("three LPs", 0xF000, 0x7, Some(0x4)),
            // Unknown or multi-group.
            ("allowed 0", 0xF000, 0, None),
            ("allowed 0, configured 0", 0, 0, None),
            // Bit 63.
            ("bit 63 intersect", 1 << 63, u64::MAX, Some(1 << 63)),
            ("bit 63 fallback", 0xF000, (1 << 63) | 1, Some(1 << 63)),
            ("64 LP fallback", 0, u64::MAX, Some(0xFFFF_0000_0000_0000)),
            ("full intersection", u64::MAX, 0xFF, Some(0xFF)),
        ];
        for &(name, configured, allowed, want) in table {
            let got = effective_mask(configured, allowed);
            assert_eq!(got, want, "{name}: {configured:#x} / {allowed:#x}");
            if let Some(m) = got {
                assert_ne!(m, 0, "{name}");
                assert_eq!(m & !allowed, 0, "{name}: within allowed");
            }
        }
    }

    #[test]
    fn effective_mask_fallback_never_takes_every_allowed_processor() {
        for n in 2..=64u32 {
            let allowed = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
            // A configured mask that cannot intersect: bits above `allowed`
            // (or none at all for 64).
            let configured = if n == 64 { 0 } else { !allowed };
            let m = effective_mask(configured, allowed).unwrap();
            let want = n.div_ceil(4).max(1);
            assert_eq!(m.count_ones(), want, "n={n}");
            assert_ne!(m, allowed, "n={n}");
            // The highest bits.
            assert_eq!(m.leading_zeros(), 64 - n, "n={n}");
        }
    }
}
