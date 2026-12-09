use super::mptcp_unavailable;
use std::io;

#[test]
fn skip_mptcp_sysctl_only_when_linux_lacks_the_protocol() {
    let directory = tempfile::tempdir().unwrap();
    let sysctl = directory.path().join("enabled");

    for (errno, expected) in [
        (libc::EPROTONOSUPPORT, true),
        (libc::ENOPROTOOPT, false),
        (libc::EACCES, false),
    ] {
        assert_eq!(
            mptcp_unavailable(&sysctl, || Err(io::Error::from_raw_os_error(errno))),
            expected,
            "socket errno {errno}"
        );
    }
    assert!(!mptcp_unavailable(&sysctl, || Ok(())));

    std::os::unix::fs::symlink("enabled", &sysctl).unwrap();
    assert!(!mptcp_unavailable(&sysctl, || panic!(
        "sysctl lookup failed"
    )));

    std::fs::remove_file(&sysctl).unwrap();
    std::fs::write(&sysctl, "0\n").unwrap();
    assert!(!mptcp_unavailable(&sysctl, || panic!(
        "sysctl already exists"
    )));
}
