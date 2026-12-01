#pragma once
#include <stdint.h>

typedef void (*GuestFunction)(void);

extern struct FixtureCpu { uint32_t lr; } cpu;

uint32_t rd32(uint32_t address);
void dispatch(uint32_t address);
GuestFunction translated_at(uint32_t address);
