/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Link this fixture once with each runtime's vi.c and compare stdout. */
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>

#include "vi.h"

static uint32_t registers[128];
static uint32_t events;
static uint64_t now = 1000000;
static uint32_t random_seed = 17;

uint64_t time_base(void) { return now; }
uint32_t hw_peek(uint32_t address, int bytes) {
  return registers[address & 127] & (bytes == 2 ? 0xffff : 0xffffffffu);
}
void graphics_retrace(void) { events = events * 7 + 1; }
void vi_display_interrupt(int index) { events = events * 7 + (uint32_t)index + 2; }
int gx_screen_copy_went_to(uint32_t address) { return address == 0; }
void gap_hit(const char *id, uint32_t address) { printf("gap %s %08x\n", id, address); }

static uint32_t next_word(void) {
  random_seed = 1664525u * random_seed + 1013904223u;
  return random_seed;
}

int main(void) {
  for (int fixture = 0; fixture < 64; fixture++) {
    registers[0] = fixture < 3 ? 0 : next_word() & 0x3fff;
    registers[2] = (uint32_t)fixture;
    registers[4] = fixture == 0 ? 0 : fixture == 1 ? 429 : fixture == 2 ? 432 : next_word() & 511;
    registers[12] = fixture <= 1 ? 525 : fixture == 2 ? 625 : next_word() & 0x03ff03ff;
    registers[16] = fixture <= 2 ? registers[12] : next_word() & 0x03ff03ff;
    registers[108] = fixture < 3 ? 0 : next_word() & 1;
    vi_timing_changed();
    printf("%.12f %d %d\n", vi_field_rate(), vi_is_pal(), vi_is_progressive());
    for (int step = 0; step < 256; step++) {
      for (int index = 0; index < 4; index++) {
        registers[48 + index * 4] = next_word() & 0x13ff03ff;
      }
      events = 0;
      vi_update(now);
      uint32_t vertical, horizontal;
      vi_read(0xcc00202c, &vertical);
      vi_read(0xcc00202e, &horizontal);
      uint64_t due = vi_next_due(now);
      printf("%u %u %u %" PRIu64 "\n", events, vertical, horizontal, due);
      now = step % 4 == 0 ? due : now + (next_word() & 0x1fffff);
    }
  }
  return 0;
}
