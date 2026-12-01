/* SPDX-License-Identifier: GPL-3.0-or-later */
#ifndef MP8_DISC_H
#define MP8_DISC_H

#include <stddef.h>
#include <stdint.h>

typedef struct Mp8Wrd Mp8Wrd;
typedef struct Mp8WrdSpan {
    uint64_t offset, size;
} Mp8WrdSpan;

/* Open borrows a Windows UTF-16 path and returns an owned handle, or NULL.
 * Close accepts NULL. Serialize access to each handle and close it only once.
 * Read buffers and output spans must be writable and independent of the handle.
 * Entry names are NUL-terminated. A NULL name selects by kind alone.
 * All integer results except the partition count are boolean success values. */
Mp8Wrd *mp8_wrd_open_windows(const uint16_t *path, size_t units);
void mp8_wrd_close(Mp8Wrd *disc);
size_t mp8_wrd_partition_count(const Mp8Wrd *disc);
int mp8_wrd_entry(const Mp8Wrd *disc, uint32_t kind, const char *name, Mp8WrdSpan *out);
int mp8_wrd_read_partition(Mp8Wrd *disc, uint64_t offset, size_t bytes, uint8_t *out);
int mp8_wrd_read_raw(Mp8Wrd *disc, uint64_t offset, size_t bytes, uint8_t *out);
int mp8_wrd_read_image(Mp8Wrd *disc, uint64_t offset, size_t bytes, uint8_t *out);

#endif
