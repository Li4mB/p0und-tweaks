//! Audit of the process rights dev mode requests. The only file the
//! choke-point scanner allows to name the forbidden rights, because it
//! asserts that none of them is requested. Not a live test: constants only.

use p0und_win::proc::{DEV_RIGHTS, IDENTITY_RIGHTS, JOB_RIGHTS};
use windows::Win32::System::Threading::{
    PROCESS_ACCESS_RIGHTS, PROCESS_ALL_ACCESS, PROCESS_CREATE_PROCESS, PROCESS_CREATE_THREAD,
    PROCESS_DUP_HANDLE, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SET_INFORMATION, PROCESS_SET_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
    PROCESS_SUSPEND_RESUME, PROCESS_TERMINATE, PROCESS_VM_OPERATION, PROCESS_VM_READ,
    PROCESS_VM_WRITE,
};

#[test]
fn rights_constants_are_pinned_exactly() {
    assert_eq!(IDENTITY_RIGHTS.0, PROCESS_QUERY_LIMITED_INFORMATION.0);
    assert_eq!(IDENTITY_RIGHTS.0, 0x1000);

    assert_eq!(
        DEV_RIGHTS.0,
        PROCESS_QUERY_LIMITED_INFORMATION.0 | PROCESS_SET_INFORMATION.0
    );
    assert_eq!(DEV_RIGHTS.0, 0x1200);

    assert_eq!(
        JOB_RIGHTS.0,
        PROCESS_QUERY_LIMITED_INFORMATION.0
            | PROCESS_SET_INFORMATION.0
            | PROCESS_SET_QUOTA.0
            | PROCESS_TERMINATE.0
    );
    assert_eq!(JOB_RIGHTS.0, 0x1301);
}

#[test]
fn no_rights_constant_has_a_forbidden_bit() {
    let forbidden = [
        PROCESS_VM_READ,
        PROCESS_VM_WRITE,
        PROCESS_VM_OPERATION,
        PROCESS_CREATE_THREAD,
        PROCESS_DUP_HANDLE,
        PROCESS_QUERY_INFORMATION,
        PROCESS_SUSPEND_RESUME,
        PROCESS_CREATE_PROCESS,
        PROCESS_SET_LIMITED_INFORMATION,
    ];
    let all: [(&str, PROCESS_ACCESS_RIGHTS); 3] = [
        ("IDENTITY_RIGHTS", IDENTITY_RIGHTS),
        ("DEV_RIGHTS", DEV_RIGHTS),
        ("JOB_RIGHTS", JOB_RIGHTS),
    ];
    for (name, r) in all {
        for f in forbidden {
            assert_eq!(r.0 & f.0, 0, "{name} has {f:?}");
        }
        assert_ne!(r, PROCESS_ALL_ACCESS, "{name}");
        // No standard or generic rights (DELETE, WRITE_DAC, ...) either.
        assert_eq!(r.0 & 0xFFFF_0000, 0, "{name}");
    }
    // Only the job handle may carry set-quota and terminate.
    for r in [IDENTITY_RIGHTS, DEV_RIGHTS] {
        assert_eq!(r.0 & (PROCESS_SET_QUOTA.0 | PROCESS_TERMINATE.0), 0);
    }
}
