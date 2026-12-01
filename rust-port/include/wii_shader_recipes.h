/* SPDX-License-Identifier: GPL-3.0-or-later */
#ifndef WII_SHADER_RECIPES_H
#define WII_SHADER_RECIPES_H

#include <stddef.h>
#include <stdint.h>

enum { WII_SHADER_RECIPE_HEADER_SIZE = 32 };
typedef int (*WiiShaderRecipeKeep)(const uint8_t *record);

/* Visits whole records in a compatible file. A visitor borrows record_bytes
 * bytes until it returns. Return the number kept, or -1 for an incompatible
 * file or torn tail. Whole records preceding a torn tail are still visited. */
int wii_shader_recipes_read(const uint8_t *data, size_t bytes, uint32_t record_bytes,
                            uint32_t title_high, uint32_t title_low, WiiShaderRecipeKeep keep);

/* Writes a WRSR header to out. Returns 1 on success, or 0 on invalid arguments. */
int wii_shader_recipes_header(uint8_t out[WII_SHADER_RECIPE_HEADER_SIZE],
                              uint32_t record_bytes, uint32_t title_high, uint32_t title_low);

#endif
