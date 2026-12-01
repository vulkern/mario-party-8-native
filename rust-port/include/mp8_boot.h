/* SPDX-License-Identifier: GPL-3.0-or-later */
#ifndef MP8_BOOT_H
#define MP8_BOOT_H

#include <stddef.h>
#include <stdint.h>

/* The boot planner borrows the disc or DOL buffers and calls the host's hooks
 * synchronously. Callback data pointers are borrowed for a single call. */
typedef struct Mp8DiscBoot {
  uint64_t program_offset, table_offset;
  uint32_t table_bytes;
} Mp8DiscBoot;

typedef struct Mp8ProgramHooks {
  void (*copy)(uint32_t address, const uint8_t *data, size_t bytes);
  void (*zero)(uint32_t address, uint32_t bytes);
  void (*verify)(const uint8_t *data, size_t bytes);
} Mp8ProgramHooks;

typedef struct Mp8FirmwareHooks {
  void (*copy)(uint32_t address, const uint8_t *data, size_t bytes);
  void (*word)(uint32_t address, uint32_t value);
  void (*hardware)(uint32_t address, uint32_t value, uint32_t bytes);
  int (*settings_raw)(uint8_t *output);
  int (*pal_video)(uint8_t region);
  uint32_t (*ios_revision)(void);
} Mp8FirmwareHooks;

int mp8_disc_boot(const uint8_t *header, size_t bytes, Mp8DiscBoot *layout);
size_t mp8_dol_size(const uint8_t *header, size_t bytes);
int mp8_dol_load(const uint8_t *data, size_t bytes, const Mp8ProgramHooks *hooks, uint32_t *entry);
int mp8_firmware_initialize(const uint8_t *header, size_t header_bytes,
                           const uint8_t *table, size_t table_bytes, uint32_t ios,
                           const Mp8FirmwareHooks *hooks);

#endif
