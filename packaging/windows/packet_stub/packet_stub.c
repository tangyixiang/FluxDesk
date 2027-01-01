/*
 * Minimal zero-dependency Packet.dll stub for EasyTier Windows --no-tun sidecar.
 *
 * FluxDesk launches easytier-core.exe exclusively with --no-tun and never uses
 * L2/FakeTCP packet capture. This clean-room stub satisfies easytier-core.exe's
 * static PE import table without bundling proprietary Npcap binaries.
 */

#include <stdint.h>

typedef uint8_t BOOLEAN;
typedef uint32_t ULONG;
typedef uint32_t UINT;
typedef uint32_t DWORD;
typedef int BOOL;
typedef void *HANDLE;
typedef void *PVOID;
typedef void *LPVOID;
typedef char *PCHAR;
typedef ULONG *PULONG;

#define STUB_FALSE 0
#define STUB_TRUE 1

BOOL __stdcall DllMain(HANDLE hinst_dll, DWORD fdw_reason, LPVOID lpv_reserved) {
    (void)hinst_dll;
    (void)fdw_reason;
    (void)lpv_reserved;
    return STUB_TRUE;
}

BOOLEAN PacketGetAdapterNames(PCHAR buffer, PULONG buffer_size) {
    if (!buffer_size) {
        return STUB_FALSE;
    }
    if (!buffer || *buffer_size < 2) {
        *buffer_size = 2;
        return STUB_FALSE;
    }
    buffer[0] = '\0';
    buffer[1] = '\0';
    *buffer_size = 2;
    return STUB_TRUE;
}

PVOID PacketOpenAdapter(PCHAR adapter_name) {
    (void)adapter_name;
    return (PVOID)0;
}

void PacketCloseAdapter(PVOID adapter) {
    (void)adapter;
}

BOOLEAN PacketSetHwFilter(PVOID adapter, ULONG filter) {
    (void)adapter;
    (void)filter;
    return STUB_FALSE;
}

BOOLEAN PacketSetBuff(PVOID adapter, int dim) {
    (void)adapter;
    (void)dim;
    return STUB_FALSE;
}

BOOLEAN PacketSetMinToCopy(PVOID adapter, int nbytes) {
    (void)adapter;
    (void)nbytes;
    return STUB_FALSE;
}

PVOID PacketAllocatePacket(void) {
    return (PVOID)0;
}

void PacketFreePacket(PVOID packet) {
    (void)packet;
}

void PacketInitPacket(PVOID packet, PVOID buffer, UINT length) {
    (void)packet;
    (void)buffer;
    (void)length;
}

BOOLEAN PacketReceivePacket(PVOID adapter, PVOID packet, BOOLEAN sync) {
    (void)adapter;
    (void)packet;
    (void)sync;
    return STUB_FALSE;
}

BOOLEAN PacketSendPacket(PVOID adapter, PVOID packet, BOOLEAN sync) {
    (void)adapter;
    (void)packet;
    (void)sync;
    return STUB_FALSE;
}
