/* Prototype adapter for Darling's statically linked dyld syscall wrapper.
 * Only file-signature commands are changed. Other operations call the original
 * wrapper through a checked trampoline. See tools/patch_darling_dyld.py.
 */
#include "codesign.h"

typedef long (*darling_pread)(int, void *, int, int64_t);
typedef long (*darling_fcntl)(int, int, long);

__attribute__((section(".text.xsim.entry"), visibility("hidden")))
long xsim_fcntl(int fd, int cmd, long argument);

static uintptr_t image_slide(void) {
    return (uintptr_t)&xsim_fcntl - XSIM_ENTRY_ADDRESS;
}

static long read_from_darling(void *context, void *buffer, int length, int64_t offset) {
    darling_pread read_at = (darling_pread)(image_slide() + XSIM_PREAD_ADDRESS);
    return read_at((int)(intptr_t)context, buffer, length, offset);
}

long xsim_fcntl(int fd, int cmd, long argument) {
    if (cmd == 83 || cmd == 97) {
        return xsim_register_file_signature(read_from_darling, (void *)(intptr_t)fd,
                                            (struct xsim_file_signature *)argument);
    }
    darling_fcntl original = (darling_fcntl)(image_slide() + XSIM_TRAMPOLINE_ADDRESS);
    return original(fd, cmd, argument);
}
