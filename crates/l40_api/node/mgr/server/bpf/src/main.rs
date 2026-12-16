// SPDX-License-Identifier: Apache-2.0 OR GPL-2.0-only

#![no_std]
#![no_main]

use aya_ebpf::{
    EbpfContext as _,
    bindings::{
        __sk_buff, BPF_TCP_NEW_SYN_RECV, BPF_TCP_TIME_WAIT, TC_ACT_UNSPEC,
        bpf_hdr_start_off::BPF_HDR_START_NET, bpf_sock, bpf_sock_tuple,
        bpf_sock_tuple__bindgen_ty_1__bindgen_ty_1 as Ipv4SocketTuple,
    },
    helpers::{bpf_sk_lookup_udp, bpf_sk_release, bpf_skb_load_bytes_relative, bpf_skc_lookup_tcp},
    macros::classifier,
    programs::TcContext,
};
use core::{ffi::c_int, mem::size_of, panic::PanicInfo, ptr};

// Temporary metadata consumed by nft at prerouting priority -149.
const DIVERT_CANDIDATE: u32 = 1 << 31;
const CURRENT_NETNS: u64 = u64::MAX;
const IPV4_FRAGMENT_BITS: u16 = 0x3fff;
const ETH_P_IP: u16 = 0x0800;
const IPPROTO_TCP: u8 = 6;
const IPPROTO_UDP: u8 = 17;

unsafe extern "C" {
    fn space_full_socket_is_transparent(socket: *mut bpf_sock) -> c_int;
    fn space_request_socket_is_transparent(socket: *mut bpf_sock) -> c_int;
    fn space_timewait_socket_is_transparent(socket: *mut bpf_sock) -> c_int;
}

#[classifier]
pub fn mark_transparent_socket(ctx: TcContext) -> i32 {
    // The classifier owns only DIVERT_CANDIDATE in the skb mark.
    let skb = ctx.as_ptr().cast::<__sk_buff>();
    unsafe {
        (*skb).mark &= !DIVERT_CANDIDATE;
        if (*skb).protocol == u32::from(ETH_P_IP.to_be()) && matches_transparent_socket(&ctx) {
            (*skb).mark |= DIVERT_CANDIDATE;
        }
    }
    TC_ACT_UNSPEC
}

#[inline(always)]
fn matches_transparent_socket(ctx: &TcContext) -> bool {
    let Some(ipv4) = load_network_header::<20>(ctx, 0) else {
        return false;
    };
    let header_words = ipv4[0] & 0x0f;
    if ipv4[0] >> 4 != 4
        || header_words < 5
        || u16::from_be_bytes([ipv4[6], ipv4[7]]) & IPV4_FRAGMENT_BITS != 0
    {
        return false;
    }

    let offset = u32::from(header_words) * 4;
    let protocol = ipv4[9];
    let ports = match protocol {
        IPPROTO_TCP => {
            load_network_header::<20>(ctx, offset).map(|tcp| [tcp[0], tcp[1], tcp[2], tcp[3]])
        }
        IPPROTO_UDP => {
            load_network_header::<8>(ctx, offset).map(|udp| [udp[0], udp[1], udp[2], udp[3]])
        }
        _ => None,
    };
    let Some([source_hi, source_lo, destination_hi, destination_lo]) = ports else {
        return false;
    };
    let mut tuple = Ipv4SocketTuple {
        saddr: u32::from_ne_bytes([ipv4[12], ipv4[13], ipv4[14], ipv4[15]]),
        daddr: u32::from_ne_bytes([ipv4[16], ipv4[17], ipv4[18], ipv4[19]]),
        sport: u16::from_ne_bytes([source_hi, source_lo]),
        dport: u16::from_ne_bytes([destination_hi, destination_lo]),
    };
    let tuple_ptr = ptr::from_mut(&mut tuple).cast::<bpf_sock_tuple>();
    let len = size_of::<Ipv4SocketTuple>() as u32;

    // The verifier tracks TCP's sock_common reference and UDP's full socket
    // reference separately. Inspect and release each in its own branch.
    unsafe {
        if protocol == IPPROTO_TCP {
            let socket = bpf_skc_lookup_tcp(ctx.as_ptr(), tuple_ptr, len, CURRENT_NETNS, 0);
            if socket.is_null() {
                return false;
            }
            let transparent = match (*socket).state {
                BPF_TCP_NEW_SYN_RECV => space_request_socket_is_transparent(socket),
                BPF_TCP_TIME_WAIT => space_timewait_socket_is_transparent(socket),
                _ => space_full_socket_is_transparent(socket),
            };
            bpf_sk_release(socket.cast());
            transparent != 0
        } else {
            let socket = bpf_sk_lookup_udp(ctx.as_ptr(), tuple_ptr, len, CURRENT_NETNS, 0);
            if socket.is_null() {
                return false;
            }
            let transparent = space_full_socket_is_transparent(socket);
            bpf_sk_release(socket.cast());
            transparent != 0
        }
    }
}

#[inline(always)]
fn load_network_header<const N: usize>(ctx: &TcContext, offset: u32) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    // The helper bounds-checks the read against the packet's network header.
    let status = unsafe {
        bpf_skb_load_bytes_relative(
            ctx.as_ptr(),
            offset,
            bytes.as_mut_ptr().cast(),
            N as u32,
            BPF_HDR_START_NET,
        )
    };
    (status == 0).then_some(bytes)
}

#[used]
#[unsafe(no_mangle)]
#[unsafe(link_section = "license")]
static LICENSE: [u8; 4] = *b"GPL\0";

#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    // All packet accesses use statically sized arrays and constant indices.
    unsafe { core::hint::unreachable_unchecked() }
}
