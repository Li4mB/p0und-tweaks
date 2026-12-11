//! Whether this process runs with an elevated (administrator) token.
//!
//! Read from the current-process token pseudo-handle with
//! `GetTokenInformation(TokenElevation)`; nothing is opened.

use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION};

use crate::pipe::CURRENT_PROCESS_TOKEN;

/// True when the process token is elevated. Any failure to ask counts as
/// "not elevated", the safe answer for a caller that wants to refuse
/// privileged work.
pub fn is_elevated() -> bool {
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    // SAFETY: `elevation` is a valid TOKEN_ELEVATION and the size passed is
    // its size; the pseudo-handle needs no opening or closing.
    let r = unsafe {
        GetTokenInformation(
            CURRENT_PROCESS_TOKEN,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    r.is_ok() && elevation.TokenIsElevated != 0
}

#[cfg(test)]
mod tests {
    #[test]
    fn asking_does_not_panic() {
        // The answer depends on how the test runs; only the call is checked.
        let _ = super::is_elevated();
    }
}
