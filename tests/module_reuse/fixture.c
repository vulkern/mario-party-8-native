#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "apploader.h"
#include "console.h"
#include "cpu.h"
#include "dispatch.h"
#include "interp.h"
#include "profile.h"
#include "title.h"

#define HEADER 0x80001000u
#define CODE (HEADER + 0x80u)

static uint8_t guest[256];
static unsigned old_calls, new_calls, fallback_calls;
struct FixtureCpu cpu;

uint32_t rd32(uint32_t address) {
  uint32_t at = address - HEADER;
  if (at > sizeof guest - 4) return 0;
  return (uint32_t)guest[at] << 24 | (uint32_t)guest[at + 1] << 16 |
         (uint32_t)guest[at + 2] << 8 | guest[at + 3];
}

static void write_word(uint32_t address, uint32_t word) {
  uint32_t at = address - HEADER;
  for (unsigned i = 0; i < 4; i++) guest[at + i] = (uint8_t)(word >> (24 - i * 8));
}

int apploader_bind(uint32_t address) { (void)address; return 0; }
void console_hand_over(uint32_t address) { (void)address; }
void interpret(uint32_t address) { (void)address; fallback_calls++; }
int title_data_path(const char *name, char *path, size_t size) {
  (void)name;
  (void)path;
  (void)size;
  return 0;
}

static void old_code(void) { old_calls++; }
static void new_code(void) { new_calls++; }

static uint32_t bound_code[2], sections[2][2];
static const ModuleFunction old_functions[] = {{0, old_code}, {4, old_code}};
static const ModuleFunction new_functions[] = {{0, new_code}, {8, new_code}};
static const uint32_t export_offsets[] = {0};
static Module old_module = {
  .name = "old REL", .code_at = 0x80, .code_bytes = 8,
  .section_count = 2, .code_section = 1, .count_field = 0xc,
  .table_field = 0x10, .table_offset = 0x4c, .id = 1,
  .functions = old_functions, .function_count = 2,
  .exports = export_offsets, .export_count = 1,
  .code = &bound_code[0], .sections = sections[0],
};
static Module new_module = {
  .name = "replacement REL", .code_at = 0x80, .code_bytes = 12,
  .section_count = 2, .code_section = 1, .count_field = 0xc,
  .table_field = 0x10, .table_offset = 0x4c, .id = 1,
  .functions = new_functions, .function_count = 2,
  .exports = export_offsets, .export_count = 1,
  .code = &bound_code[1], .sections = sections[1],
};
static const Module *const modules[] = {&old_module, &new_module};
static const Title fixture_title = {.modules = modules, .module_count = 2};
const Title *title = &fixture_title;

static void link_rel(Module *module, uint32_t word) {
  memset(guest, 0, sizeof guest);
  write_word(HEADER, module->id);
  write_word(HEADER + module->count_field, module->section_count);
  write_word(HEADER + module->table_field, HEADER + module->table_offset);
  uint32_t code_section = HEADER + module->table_offset + 8 * module->code_section;
  write_word(code_section, CODE | 1);
  write_word(code_section + 4, module->code_bytes);
  for (uint32_t at = 0; at < module->code_bytes; at += 4) write_word(CODE + at, word);
  uint64_t hash = UINT64_C(0xcbf29ce484222325);
  for (uint32_t i = 0; i < module->code_bytes; i++) {
    hash = (hash ^ guest[CODE - HEADER + i]) * UINT64_C(0x100000001b3);
  }
  module->check = hash;
}

static void check(int condition, const char *message) {
  if (condition) return;
  fprintf(stderr, "FAIL: %s\n", message);
  exit(EXIT_FAILURE);
}

int main(void) {
  fill_code_slots();
  link_rel(&old_module, 0x4e800020u);
  dispatch(CODE);
  dispatch(CODE + 4);
  check(old_calls == 2 && translated_at(CODE) == old_code, "the unchanged REL failed to stay bound");

  link_rel(&new_module, 0x60000000u);
  dispatch(CODE);
  check(old_calls == 2 && new_calls == 1, "old translation was reused after a same-ID replacement");
  check(translated_at(CODE + 4) == NULL, "old-only dispatch slot survived replacement");
  dispatch(CODE + 8);
  check(new_calls == 2 && fallback_calls == 0, "replacement functions failed to dispatch natively");

  // First enter the smaller module via a slot that the larger one never owned.
  // This binds its shared slot before lazy invalidation removes the larger module.
  link_rel(&old_module, 0x4e800020u);
  dispatch(CODE + 4);
  check(translated_at(CODE + 8) == NULL, "a larger REL's old-only dispatch slot survived replacement");
  check(translated_at(CODE) == old_code, "invalidating old slots erased the new owner of the shared slot");
  dispatch(CODE);
  check(old_calls == 4 && fallback_calls == 0, "the rebound REL failed to dispatch natively");

  write_word(HEADER + old_module.table_field, 0);
  check(translated_at(CODE) == NULL, "an unlinked REL stayed registered despite a changed section table");
  puts("Same-ID REL replacement, dispatch ownership and unlink checks passed.");
  return EXIT_SUCCESS;
}
