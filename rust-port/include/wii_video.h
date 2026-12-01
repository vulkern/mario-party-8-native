/* SPDX-License-Identifier: GPL-3.0-or-later */
#ifndef WII_VIDEO_H
#define WII_VIDEO_H

#include <stdint.h>

typedef struct WiiVideoTiming {
  double half_line_ticks;
  uint32_t odd_half_lines, frame_half_lines, half_line_width;
} WiiVideoTiming;

typedef struct WiiVideoBeam {
  uint64_t origin, done_through;
} WiiVideoBeam;

typedef struct WiiVideoInterrupts {
  uint32_t word[4];
} WiiVideoInterrupts;

WiiVideoTiming wii_vi_timing(uint32_t vertical, uint32_t horizontal, uint32_t odd, uint32_t even, uint32_t clock);
uint32_t wii_vi_advance(WiiVideoBeam *beam, WiiVideoTiming timing, uint64_t now, WiiVideoInterrupts interrupts);
uint64_t wii_vi_next_due(const WiiVideoBeam *beam, WiiVideoTiming timing, uint64_t now, WiiVideoInterrupts interrupts);
uint32_t wii_vi_position(const WiiVideoBeam *beam, WiiVideoTiming timing, uint64_t now, int vertical);

#endif
