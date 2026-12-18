#ifndef OPENSOUNDCARD_FFI_LAYOUT_H
#define OPENSOUNDCARD_FFI_LAYOUT_H

#include "opensoundcard_ffi.h"

#include <stddef.h>

_Static_assert(sizeof(struct OscProtocolFrameInfo) == 28,
               "OscProtocolFrameInfo ABI drift");
_Static_assert(sizeof(struct OscProtocolTxConfig) == 36,
               "OscProtocolTxConfig ABI drift");
_Static_assert(sizeof(struct OscStageboxIdentityVariant) == 64,
               "OscStageboxIdentityVariant ABI drift");
_Static_assert(sizeof(struct OscStageboxConsoleResponse) == 12,
               "OscStageboxConsoleResponse ABI drift");
_Static_assert(offsetof(struct OscProtocolTxConfig, struct_size) == 0,
               "OscProtocolTxConfig size prefix moved");
_Static_assert(sizeof(struct OscAes67StreamConfig) == 56,
               "OscAes67StreamConfig ABI drift");
_Static_assert(sizeof(struct OscAes67PacketInfo) == 64,
               "OscAes67PacketInfo ABI drift");
_Static_assert(sizeof(struct OscAes67PlayoutStats) == 40,
               "OscAes67PlayoutStats ABI drift");
_Static_assert(sizeof(struct OscAes67ControlConfig) == 84,
               "OscAes67ControlConfig ABI drift");
_Static_assert(sizeof(struct OscAes67ControlSnapshot) == 112,
               "OscAes67ControlSnapshot ABI drift");
_Static_assert(sizeof(struct OscAes67DiscoveredStream) == 128,
               "OscAes67DiscoveredStream ABI drift");
_Static_assert(sizeof(struct OscStatusSnapshot) == 104,
               "OscStatusSnapshot ABI drift");
_Static_assert(offsetof(struct OscStatusSnapshot, struct_size) == 0,
               "OscStatusSnapshot size prefix moved");

#endif
