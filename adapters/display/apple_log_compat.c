#include <stdint.h>

/* Apple splits error-level logging into this entry point. Darling already
 * implements the general logger with the same arguments, so preserve them. */
extern void _os_log_impl(void *, void *, uint8_t, const char *, uint8_t *, uint32_t);

void _os_log_error_impl(void *image, void *log, uint8_t type, const char *format,
                        uint8_t *arguments, uint32_t size)
{
    _os_log_impl(image, log, type, format, arguments, size);
}
