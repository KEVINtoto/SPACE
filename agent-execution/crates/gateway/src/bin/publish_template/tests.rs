use std::{
    fs::{self, File, FileTimes},
    io::Read,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tar::Archive;

use super::{archive, recipe};

const ARCHIVE_FILES: &[&str] = &[
    "bin/agent-browserd",
    "bin/agent-computerd",
    "bin/agent-guest-ctl",
    "guest/agent-sandbox.nft",
    "guest/chromium-policy.json",
    "guest/exec-after-init",
    "guest/init.sh",
    "guest/install.sh",
    "guest/launch",
];

#[test]
fn packs_a_deterministic_archive_of_linux_binaries_and_guest_assets() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let binaries = root.join("bin");
    let guest = root.join("guest");
    fs::create_dir(&binaries).unwrap();
    fs::create_dir(&guest).unwrap();

    let fixture = |entry: &str| {
        let mut bytes = if entry.starts_with("bin/") {
            let mut elf = vec![0_u8; 64];
            elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
            elf[16] = 3;
            elf[18] = 62;
            elf
        } else {
            Vec::new()
        };
        bytes.extend_from_slice(entry.as_bytes());
        bytes
    };
    for entry in ARCHIVE_FILES {
        fs::write(root.join(entry), fixture(entry)).unwrap();
    }

    let first = root.join("first.tar");
    let digest = archive::pack(&binaries, &guest, &first).unwrap();
    for entry in ARCHIVE_FILES {
        File::open(root.join(entry))
            .unwrap()
            .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(9)))
            .unwrap();
    }
    let second = root.join("second.tar");
    assert_eq!(archive::pack(&binaries, &guest, &second).unwrap(), digest);
    let first_bytes = fs::read(first).unwrap();
    assert_eq!(digest, hex::encode(Sha256::digest(&first_bytes)));
    assert_eq!(first_bytes, fs::read(second).unwrap());

    let mut tar = Archive::new(first_bytes.as_slice());
    let mut entries = tar.entries().unwrap();
    for expected in ARCHIVE_FILES {
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap(), Path::new(expected));
        assert_eq!(entry.header().uid().unwrap(), 0);
        assert_eq!(entry.header().mtime().unwrap(), 0);
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        assert_eq!(data, fixture(expected));
    }
    assert!(entries.next().is_none());

    let mut arm = fixture("bin/agent-computerd");
    arm[18] = 183;
    fs::write(binaries.join("agent-computerd"), arm).unwrap();
    let rejected = root.join("rejected.tar");
    assert!(archive::pack(&binaries, &guest, &rejected).is_err());
    assert!(!rejected.exists());
}

#[test]
fn translates_checkout_recipe_into_admin_wire_format_with_explicit_promotion() {
    let file = tempfile::NamedTempFile::new().unwrap();
    fs::write(
        file.path(),
        r#"
[metadata]
name = "agent-sandbox"
base = "agent-browser"
description = "Synthetic desktop"
vcpu = 2
memory_mib = 4
disk_size_mb = 8

[[steps]]
type = "copy"
name = "Copy agent"
source = "bin/agent-computerd"
dest = "/usr/local/bin/agent-computerd"

[[steps]]
type = "run"
command = "/usr/local/bin/fixture-install"
user = "root"

[[steps]]
type = "set-runtime"
[steps.declaration]
schema_version = 2
apps = []
"#,
    )
    .unwrap();

    let base = format!("agent-browser@blake3:{}", "a".repeat(64));
    let blob = "b".repeat(64);
    let request: Value =
        serde_json::from_str(&recipe::request(file.path(), &base, &blob, vec![]).unwrap()).unwrap();
    assert_eq!(
        request,
        json!({
            "recipe": {
                "metadata": {"description": "Synthetic desktop"},
                "build_config": {"vcpu": 2, "memory_bytes": 4_194_304, "disk_bytes": 8_388_608},
                "origin": {"from_template": {"base": base}},
                "steps": [
                    {"display_name": "Copy agent", "copy": {
                        "source_path": "bin/agent-computerd",
                        "blob_sha256": blob,
                        "dest": "/usr/local/bin/agent-computerd"
                    }},
                    {"run": {"command": "/usr/local/bin/fixture-install", "user": "root"}},
                    {"set_runtime": {"schema_version": 2, "apps": []}}
                ]
            },
            "publish_tags": []
        })
    );
    let request: Value = serde_json::from_str(
        &recipe::request(file.path(), &base, &blob, vec!["latest".into()]).unwrap(),
    )
    .unwrap();
    assert_eq!(request["publish_tags"], json!(["latest"]));

    for mutable in ["agent-browser", "agent-browser:latest", "seed@blake3:abcd"] {
        assert!(recipe::request(file.path(), mutable, &blob, vec![]).is_err());
    }
    assert!(recipe::request(file.path(), &base, &format!("sha256:{blob}"), vec![]).is_err());
}
