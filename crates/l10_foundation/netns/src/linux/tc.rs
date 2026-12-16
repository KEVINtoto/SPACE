use std::os::fd::{AsRawFd, BorrowedFd};

use futures_util::StreamExt as _;
use rtnetlink::packet_core::{
    NLM_F_ACK, NLM_F_CREATE, NLM_F_EXCL, NLM_F_REPLACE, NLM_F_REQUEST, NetlinkMessage,
    NetlinkPayload,
};
use rtnetlink::packet_route::RouteNetlinkMessage;
use rtnetlink::packet_route::tc::{
    TcAttribute, TcBpfFlags, TcFilterBpfOption, TcHandle, TcMessage, TcOption,
};

use super::{Netlink, NetlinkError};

impl Netlink {
    /// Attaches a device-owned direct-action classifier at a fixed ingress filter address.
    /// The caller owns this priority and handle. Replacement leaves one filter on retry.
    pub async fn replace_ingress_bpf_filter(
        &self,
        index: i32,
        priority: u16,
        handle: u32,
        name: &str,
        program: BorrowedFd<'_>,
    ) -> Result<(), NetlinkError> {
        let mut qdisc = TcMessage::with_index(index);
        qdisc.header.parent = TcHandle::INGRESS;
        qdisc.header.handle = TcHandle::from(0xffff0000);
        qdisc.attributes.push(TcAttribute::Kind("clsact".into()));
        match self
            .tc_request(
                RouteNetlinkMessage::NewQueueDiscipline(qdisc),
                NLM_F_CREATE | NLM_F_EXCL,
            )
            .await
        {
            Ok(()) => (),
            Err(error) if has_errno(&error, libc::EEXIST) => (),
            Err(error) => return Err(error),
        }

        let mut filter = ingress_filter(index, priority, handle);
        filter.attributes.push(TcAttribute::Options(vec![
            TcOption::Bpf(TcFilterBpfOption::ProgFd(
                program.as_raw_fd().cast_unsigned(),
            )),
            TcOption::Bpf(TcFilterBpfOption::ProgName(name.into())),
            TcOption::Bpf(TcFilterBpfOption::Flags(TcBpfFlags::DirectAction)),
        ]));
        self.tc_request(
            RouteNetlinkMessage::NewTrafficFilter(filter),
            NLM_F_CREATE | NLM_F_REPLACE,
        )
        .await
    }

    /// Removes the same fixed filter address. A slot without an ingress qdisc or
    /// filter is already clean.
    pub async fn remove_ingress_bpf_filter(
        &self,
        index: i32,
        priority: u16,
        handle: u32,
    ) -> Result<(), NetlinkError> {
        let mut queue = self.handle.qdisc().get().index(index).execute();
        let mut clsact_present = false;
        while let Some(qdisc) = queue.next().await {
            let qdisc = qdisc.map_err(NetlinkError)?;
            clsact_present |= qdisc
                .attributes
                .iter()
                .any(|attr| matches!(attr, TcAttribute::Kind(kind) if kind == "clsact"));
        }
        if !clsact_present {
            return Ok(());
        }

        let filter = ingress_filter(index, priority, handle);
        match self
            .tc_request(RouteNetlinkMessage::DelTrafficFilter(filter), 0)
            .await
        {
            Err(error) if has_errno(&error, libc::ENOENT) => Ok(()),
            result => result,
        }
    }

    async fn tc_request(
        &self,
        request: RouteNetlinkMessage,
        flags: u16,
    ) -> Result<(), NetlinkError> {
        let mut request = NetlinkMessage::from(request);
        request.header.flags = NLM_F_REQUEST | NLM_F_ACK | flags;
        let mut response = self.handle.clone().request(request).map_err(NetlinkError)?;
        while let Some(message) = response.next().await {
            if let NetlinkPayload::Error(error) = message.payload
                && error.code.is_some()
            {
                return Err(NetlinkError(rtnetlink::Error::NetlinkError(error)));
            }
        }
        Ok(())
    }
}

fn ingress_filter(index: i32, priority: u16, handle: u32) -> TcMessage {
    let mut filter = TcMessage::with_index(index);
    filter.header.parent = TcHandle {
        major: 0xffff,
        minor: TcHandle::MIN_INGRESS,
    };
    filter.header.handle = handle.into();
    filter.header.info = (u32::from(priority) << 16) | u32::from((libc::ETH_P_ALL as u16).to_be());
    filter.attributes.push(TcAttribute::Kind("bpf".into()));
    filter
}

fn has_errno(error: &NetlinkError, errno: i32) -> bool {
    matches!(&error.0, rtnetlink::Error::NetlinkError(error) if error.raw_code() == -errno)
}
