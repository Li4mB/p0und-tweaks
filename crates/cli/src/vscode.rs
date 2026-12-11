//! `p0und vscode-profile`: write the gaming VS Code profile file.
//!
//! Only writes `p0und-gaming.code-profile`; it never edits VS Code's own
//! settings. Importing is a manual step in VS Code.

use std::io::Write;
use std::path::Path;

use p0und_core::vscode_profile::write_gaming_profile;

/// Write the profile into `out` (or `default_dir`) and print the path and the
/// manual import steps. Exit 0, or 1 with a clear message.
pub fn vscode_profile_command(
    default_dir: &Path,
    out_dir: Option<&Path>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let dir = out_dir.unwrap_or(default_dir);
    match write_gaming_profile(dir) {
        Ok(path) => {
            let _ = writeln!(
                out,
                "wrote {}\n\n\
                 To use it (p0und does not change VS Code itself):\n\
                 1. In VS Code open the Command Palette (Ctrl+Shift+P).\n\
                 2. Run \"Profiles: Import Profile...\".\n\
                 3. Choose \"Select File\" and pick the file above.\n\
                 4. Review the profile and press Create. Switch to it when you work during a game.",
                path.display()
            );
            0
        }
        Err(e) => {
            let _ = writeln!(
                err,
                "p0und: cannot write the profile in {}: {e}",
                dir.display()
            );
            1
        }
    }
}
