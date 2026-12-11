//! The interactive user's name in `DOMAIN\user` form.

use std::io;

use windows::core::PWSTR;
use windows::Win32::Security::Authentication::Identity::{GetUserNameExW, NameSamCompatible};

/// `DOMAIN\user` (for a local account, `MACHINE\user`) from
/// `GetUserNameExW(NameSamCompatible)`.
pub fn current_user_name() -> io::Result<String> {
    // DNLEN + 1 + UNLEN + 1 is 273; leave generous room.
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` has room for `len` UTF-16 units; on success `len` is the
    // number written, excluding the terminating NUL.
    if !unsafe { GetUserNameExW(NameSamCompatible, Some(PWSTR(buf.as_mut_ptr())), &mut len) } {
        return Err(io::Error::last_os_error());
    }
    let name = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    if name.is_empty() {
        return Err(io::Error::other("empty user name"));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    #[test]
    fn name_has_a_domain_part() {
        let n = super::current_user_name().unwrap();
        assert!(n.contains(std::path::MAIN_SEPARATOR), "{n}");
    }
}
