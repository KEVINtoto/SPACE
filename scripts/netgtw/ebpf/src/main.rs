use aya::programs::{SchedClassifier, TcAttach, TcAttachType, tc};
use aya::{Btf, EbpfLoader};
use std::env;
use std::error::Error;
use std::ffi::CString;
use std::io::{self, Write};

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let usage = "usage: space-ebpf-divert BPF_OBJECT INTERFACE [INTERFACE ...]";
    let object = args.next().ok_or(usage)?;
    let mut interfaces = args.peekable();
    if interfaces.peek().is_none() {
        return Err(usage.into());
    }

    let btf = Btf::from_sys_fs()?;
    let mut bpf = EbpfLoader::new().btf(&btf).load_file(object)?;
    let program: &mut SchedClassifier = bpf
        .program_mut("mark_transparent_socket")
        .ok_or("BPF object is missing mark_transparent_socket")?
        .try_into()?;
    program.load()?;
    for interface in interfaces {
        let interface = CString::new(interface.as_encoded_bytes())?;
        tc::qdisc_add_clsact(interface.as_c_str())?;
        program.attach(
            interface.as_c_str(),
            TcAttach::Netlink {
                parent: TcAttachType::Ingress.into(),
                options: tc::NlOptions::default(),
            },
        )?;
    }
    println!("ready");
    io::stdout().flush()?;

    // Holding the Aya links keeps the probe filters attached. EOF drops them.
    io::copy(&mut io::stdin().lock(), &mut io::sink())?;
    Ok(())
}
