use std::os::fd::AsFd as _;
use std::path::PathBuf;

use aya::programs::SchedClassifier;
use aya::{Btf, EbpfLoader};
use pplx_space_netns::{NetnsEnterError, run_in_netns, with_netlink};

use super::TAP_DEVICE;

const CLASSIFIER: &str = "mark_transparent_socket";
const FILTER_NAME: &str = "space-ebpf-divert";
const FILTER_PRIORITY: u16 = 49100;
const FILTER_HANDLE: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum DivertError {
    #[error(transparent)]
    Namespace(#[from] NetnsEnterError),
    #[error("failed to read host kernel BTF for socket divert: {0}")]
    Btf(#[from] aya::BtfError),
    #[error("failed to load the socket divert object {object}: {source}")]
    Object {
        object: PathBuf,
        #[source]
        source: Box<aya::EbpfError>,
    },
    #[error("socket divert object is missing {CLASSIFIER}")]
    MissingClassifier,
    #[error("failed to prepare the socket divert classifier: {0}")]
    Classifier(#[from] aya::programs::ProgramError),
    #[error("failed to update socket divert ingress filters: {0}")]
    Filters(String),
}

pub(super) fn install(ns: &str, vpeer: &str, object: PathBuf) -> Result<(), DivertError> {
    let vpeer = vpeer.to_owned();
    run_in_netns(ns, move || {
        let btf = Btf::from_sys_fs()?;
        let mut bpf = EbpfLoader::new()
            .btf(&btf)
            .load_file(&object)
            .map_err(|source| DivertError::Object {
                object,
                source: Box::new(source),
            })?;
        let classifier: &mut SchedClassifier = bpf
            .program_mut(CLASSIFIER)
            .ok_or(DivertError::MissingClassifier)?
            .try_into()?;
        classifier.load()?;
        let fd = classifier
            .fd()?
            .try_clone()
            .map_err(aya::programs::ProgramError::IOError)?;

        // The network devices own the filters. Node-manager and gateway
        // restarts keep them attached, and deleting the namespace removes them.
        with_netlink(move |netlink| {
            Box::pin(async move {
                let tap_index = netlink.require_link_index(TAP_DEVICE).await?.cast_signed();
                let vpeer_index = netlink.require_link_index(&vpeer).await?.cast_signed();
                for index in [tap_index, vpeer_index] {
                    netlink
                        .replace_ingress_bpf_filter(
                            index,
                            FILTER_PRIORITY,
                            FILTER_HANDLE,
                            FILTER_NAME,
                            fd.as_fd(),
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                }
                Ok(())
            })
        })
        .map_err(DivertError::Filters)
    })
}

pub(super) fn remove(ns: &str, vpeer: &str) -> Result<(), DivertError> {
    let vpeer = vpeer.to_owned();
    run_in_netns(ns, move || {
        with_netlink(move |netlink| {
            Box::pin(async move {
                for name in [TAP_DEVICE, &vpeer] {
                    let index = netlink.require_link_index(name).await?.cast_signed();
                    netlink
                        .remove_ingress_bpf_filter(index, FILTER_PRIORITY, FILTER_HANDLE)
                        .await
                        .map_err(|error| error.to_string())?;
                }
                Ok(())
            })
        })
        .map_err(DivertError::Filters)
    })
}
