//! The saved state of the big switch.

use std::path::PathBuf;

use p0und_core::switch::SwitchConfig;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!("p0und-switch-it-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn with_no_file_the_switch_is_off_and_nothing_is_ticked() {
    let d = TempDir::new("missing");
    let c = SwitchConfig::load(&d.0).unwrap();
    assert!(!c.on);
    assert!(c.keys.is_empty());
    assert_eq!(c, SwitchConfig::default());
}

#[test]
fn what_is_saved_is_what_is_loaded() {
    let d = TempDir::new("roundtrip");
    let c = SwitchConfig {
        on: true,
        keys: vec!["recording".to_string(), "updates".to_string()],
        ..SwitchConfig::default()
    };
    c.save(&d.0).unwrap();
    assert_eq!(SwitchConfig::load(&d.0).unwrap(), c);
    assert!(d.0.join(SwitchConfig::FILE).is_file());
}

#[test]
fn saving_creates_the_folder() {
    let d = TempDir::new("mkdir");
    let nested = d.0.join("a").join("b");
    SwitchConfig::default().save(&nested).unwrap();
    assert!(nested.join(SwitchConfig::FILE).is_file());
}

#[test]
fn a_damaged_file_is_an_error_that_names_the_file() {
    let d = TempDir::new("damaged");
    std::fs::write(d.0.join(SwitchConfig::FILE), "on = maybe").unwrap();
    let err = SwitchConfig::load(&d.0).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains(SwitchConfig::FILE), "{err}");
}

#[test]
fn a_file_from_a_future_version_with_extra_fields_still_loads() {
    let d = TempDir::new("future");
    std::fs::write(
        d.0.join(SwitchConfig::FILE),
        "version = 9\non = true\nkeys = [\"recording\"]\nsomething_new = 3\n",
    )
    .unwrap();
    let c = SwitchConfig::load(&d.0).unwrap();
    assert!(c.on);
    assert_eq!(c.keys, vec!["recording".to_string()]);
}
