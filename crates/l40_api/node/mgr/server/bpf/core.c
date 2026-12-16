// SPDX-License-Identifier: Apache-2.0 OR GPL-2.0-only
#include <linux/bpf.h>
#include <bpf/bpf_core_read.h>
#include <bpf/bpf_helpers.h>

#define CORE_TYPE __attribute__((preserve_access_index))
#define INLINE_INTO_CLASSIFIER __attribute__((always_inline))

struct inet_sock {
    unsigned long inet_flags;
} CORE_TYPE;

// CO-RE ignores the flavor suffix when looking up this legacy layout.
struct inet_sock___legacy {
    __u8 transparent : 1;
} CORE_TYPE;

struct inet_request_sock {
    __u16 no_srccheck : 1;
} CORE_TYPE;

struct inet_timewait_sock {
    __u32 tw_transparent : 1;
} CORE_TYPE;

// The target BTF enum is anonymous. CO-RE matches the member by name and
// relocates its value; the initializer below is only a compile-time sample.
extern enum { INET_FLAGS_TRANSPARENT = 15 } inet_flag_type;

extern void *bpf_rdonly_cast(const void *object, __u32 type_id) __ksym;

#define CORE_CAST(pointer, type) \
    ((const type *)bpf_rdonly_cast((pointer), bpf_core_type_id_kernel(type)))

// Keep each lookup's pointer provenance visible to the verifier.
INLINE_INTO_CLASSIFIER int space_full_socket_is_transparent(struct bpf_sock *socket)
{
    const struct inet_sock___legacy *legacy = (const void *)0;

    if (bpf_core_field_exists(legacy->transparent)) {
        legacy = CORE_CAST(socket, struct inet_sock___legacy);
        return BPF_CORE_READ_BITFIELD_PROBED(legacy, transparent) != 0;
    }

    const struct inet_sock *inet = CORE_CAST(socket, struct inet_sock);
    unsigned long flag = bpf_core_enum_value(inet_flag_type, INET_FLAGS_TRANSPARENT);
    return (inet->inet_flags & (1UL << flag)) != 0;
}

INLINE_INTO_CLASSIFIER int space_request_socket_is_transparent(struct bpf_sock *socket)
{
    const struct inet_request_sock *request = CORE_CAST(socket, struct inet_request_sock);
    return BPF_CORE_READ_BITFIELD_PROBED(request, no_srccheck) != 0;
}

INLINE_INTO_CLASSIFIER int space_timewait_socket_is_transparent(struct bpf_sock *socket)
{
    const struct inet_timewait_sock *timewait = CORE_CAST(socket, struct inet_timewait_sock);
    return BPF_CORE_READ_BITFIELD_PROBED(timewait, tw_transparent) != 0;
}
