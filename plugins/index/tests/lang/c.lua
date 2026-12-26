-- C tests. Most cases here also exercise the C++ indexer to confirm shared
-- C-header constructs (typedefs, enums, includes, guards) work the same way
-- under both `c` and `cpp`. C++-specific syntax lives in cpp.lua.

local th = require("@maki/test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local idx_with_meta = helpers.idx_with_meta
local has = helpers.has
local lacks = helpers.lacks

case("c_all_sections", function()
  local src = [==[
/** Module header */
#include <stdio.h>
#include "my_lib.h"

#define MAX_SIZE 256
#define VERSION "1.0"

typedef struct {
    int x;
    int y;
} Point;

typedef enum {
    RED,
    GREEN,
    BLUE,
} Color;

typedef unsigned int uint32;

struct Node {
    int value;
    struct Node *next;
};

enum Direction {
    UP,
    DOWN,
};

/** Add two numbers */
int add(int a, int b);

void process(const char *input, size_t len);

int main(int argc, char **argv) {
    return 0;
}
]==]
  for _, lang in ipairs({ "c", "cpp" }) do
    local out = idx(src, lang)
    has(out, {
      "imports:",
      "stdio.h",
      "my_lib.h",
      "consts:",
      "MAX_SIZE 256",
      "VERSION",
      "types:",
      "typedef struct",
      "int x",
      "int y",
      "typedef enum",
      "RED",
      "GREEN",
      "typedef unsigned int uint32",
      "struct Node",
      "enum Direction",
      "UP",
      "fns:",
      "int add(int a, int b)",
      "void process(const char *input, size_t len)",
      "int main(int argc, char **argv)",
    })
  end
end)

case("c_extern_c_wrapped", function()
  local src = [==[
#include <glib.h>

G_BEGIN_DECLS

#define MAX_SIZE 256

typedef enum {
    RED,
    GREEN,
    BLUE,
} Color;

typedef struct {
    int x;
    int y;
} Point;

int add(int a, int b);
void process(const char *input, size_t len);

G_END_DECLS
]==]
  for _, lang in ipairs({ "c", "cpp" }) do
    local out = idx(src, lang)
    has(out, {
      "imports:",
      "glib.h",
      "consts:",
      "MAX_SIZE 256",
      "types:",
      "enum",
      "RED",
      "GREEN",
      "BLUE",
      "struct",
      "int x",
      "int y",
      "fns:",
      "int add(int a, int b)",
      "void process(const char *input, size_t len)",
    })
  end
end)

case("c_extern_c", function()
  local src = [==[
#include <stdio.h>

#ifdef __cplusplus
extern "C" {
#endif

#define MAX_SIZE 256

typedef enum {
    RED,
    GREEN,
    BLUE,
} Color;

typedef struct {
    int x;
    int y;
} Point;

int add(int a, int b);
void process(const char *input, size_t len);

#ifdef __cplusplus
}
#endif
]==]
  for _, lang in ipairs({ "c", "cpp" }) do
    local out = idx(src, lang)
    has(out, {
      "imports:",
      "stdio.h",
      "consts:",
      "MAX_SIZE 256",
      "types:",
      "enum",
      "RED",
      "GREEN",
      "BLUE",
      "struct",
      "int x",
      "int y",
      "fns:",
      "int add(int a, int b)",
      "void process(const char *input, size_t len)",
    })
  end
end)

case("c_single_include_guards", function()
  local src = [==[
#ifndef __MY_HEADER_H__
#define __MY_HEADER_H__
#include <stdio.h>

#define MAX_SIZE 256

typedef enum {
    RED,
    GREEN,
    BLUE,
} Color;

typedef struct {
    int x;
    int y;
} Point;

int add(int a, int b);
void process(const char *input, size_t len);

#endif /* __MY_HEADER_H__ */
]==]
  for _, lang in ipairs({ "c", "cpp" }) do
    local out = idx(src, lang)
    has(out, {
      "imports:",
      "stdio.h",
      "consts:",
      "MAX_SIZE 256",
      "types:",
      "enum",
      "RED",
      "GREEN",
      "BLUE",
      "struct",
      "int x",
      "int y",
      "fns:",
      "int add(int a, int b)",
      "void process(const char *input, size_t len)",
    })
  end
end)

case("c_struct_fields_are_plain_children", function()
  local src = [==[
struct Config {
    int port;
    char *host;
    int timeout;
};
]==]
  local text, meta = idx_with_meta(src, "c")
  helpers.assert_fields_no_ranged_meta(text, meta, "struct Config", { "int port", "int timeout" })
end)

case("c_many_fields_truncated_dim_meta", function()
  local src = [==[
struct Big {
    int a;
    int b;
    int c;
    int d;
    int e;
    int f;
    int g;
    int h;
    int i;
    int j;
};
]==]
  local text, meta = idx_with_meta(src, "c")
  helpers.assert_truncated_dim(text, meta)
end)

case("c_single_include_pragma", function()
  local src = [==[
#pragma "once"
#include <stdio.h>

#define MAX_SIZE 256

typedef enum {
    RED,
    GREEN,
    BLUE,
} Color;

typedef struct {
    int x;
    int y;
} Point;

int add(int a, int b);
void process(const char *input, size_t len);
]==]
  for _, lang in ipairs({ "c", "cpp" }) do
    local out = idx(src, lang)
    has(out, {
      "imports:",
      "stdio.h",
      "consts:",
      "MAX_SIZE 256",
      "types:",
      "enum",
      "RED",
      "GREEN",
      "BLUE",
      "struct",
      "int x",
      "int y",
      "fns:",
      "int add(int a, int b)",
      "void process(const char *input, size_t len)",
    })
  end
end)

case("c_pointer_return_types", function()
  local src = [==[
static const char *name(void) { return 0; }
char **argv_dup(char **argv);
]==]
  has(idx(src, "c"), { "char *name(void)", "char **argv_dup(char **argv)" })
end)

case("c_typedef_lists_every_alias", function()
  local src = [==[
typedef struct _Foo { int x; } Foo, *PFoo;
typedef union U U;
]==]
  has(idx(src, "c"), { "typedef struct _Foo Foo, *PFoo", "int x", "union U" })
end)

case("c_nested_conditionals", function()
  local src = [==[
#ifndef GUARD_H
#define GUARD_H
#if defined(A)
#ifdef B
int deep(void);
struct Deep { int x; };
#else
int in_else(void);
#endif
#endif
extern "C" {
#ifdef C
typedef int nested_t;
#endif
}
#endif
]==]
  local out = idx(src, "c")
  has(out, { "int deep(void)", "struct Deep", "int x", "typedef int nested_t" })
  -- GUARD_H is the include guard, which the index leaves out.
  lacks(out, { "in_else", "GUARD_H" })
end)

case("c_define_range_ends_on_its_own_line", function()
  local out = idx("#define A 1\n#define B(x) \\\n  ((x) + 1)\nint f(void);\n", "c")
  has(out, { "A 1 [1]", "B(x) ((x) + 1) [2-3]", "int f(void) [4]" })
end)

case("c_macro_body_is_shown", function()
  local src = "#define SIZE(B) (((B) & ~BIT) ? (B) & ~BIT : BIT)\n"
  has(idx(src, "c"), { "macros:", "SIZE(B) (((B) & ~BIT) ? (B) & ~BIT : BIT)" })
end)

case("c_long_macro_body_is_truncated", function()
  local out = idx("#define LONG(x) (" .. string.rep("x + ", 40) .. "x)\n", "c")
  has(out, { "LONG(x) (x + x + ", "[truncated]" })
end)

case("c_macro_without_body", function()
  has(idx("#define NOTHING(x)\n", "c"), { "NOTHING(x) [1]" })
end)

case("c_file_scope_variables", function()
  local src = [==[
static int count = 0;
static unsigned int *uid_table, *guid_table;
extern const char *name;
int plain;
]==]
  has(idx(src, "c"), {
    "consts:",
    "static int count = 0 [1]",
    "static unsigned int *uid_table, *guid_table [2]",
    "extern const char *name [3]",
    "int plain [4]",
  })
end)

case("c_designated_initializer_members", function()
  local src = [==[
static struct ops table = {
	.open = open_v2,
	.read = read_v2,
};
]==]
  local out = idx(src, "c")
  has(out, { "static struct ops table [1-4]", ".open = open_v2", ".read = read_v2" })
  lacks(out, { "table = {" })
end)

case("c_long_initializer_is_truncated", function()
  local out = idx("static int t[] = {" .. string.rep("1, ", 30) .. "1};\n", "c")
  has(out, { "static int t[] = {1, 1,", "[truncated]" })
end)

case("c_include_guard_is_not_a_constant", function()
  local src = "#ifndef MY_H\n#define MY_H\n#define MAX 4\n#endif\n"
  local out = idx(src, "c")
  has(out, { "MAX 4" })
  lacks(out, { "MY_H" })
end)

case("c_define_without_value_outside_guard_stays", function()
  has(idx("#ifdef DEBUG\n#define TRACE\n#endif\n", "c"), { "TRACE [2]" })
end)

case("c_inline_struct_variable_shows_its_tag_and_truncates_fields", function()
  local fields = {}
  for i = 1, 12 do
    fields[#fields + 1] = "  int f" .. i .. ";"
  end
  local src = "static struct {\n" .. table.concat(fields, "\n") .. "\n} state;\n"
  local out = idx(src, "c")
  has(out, { "static struct state [1-14]", "int f1", "int f8", "[4 more truncated]" })
  lacks(out, { "int f9", "{" })
end)

case("c_designated_table_truncates_members", function()
  local rows = {}
  for i = 1, 30 do
    rows[#rows + 1] = ("  [SYS_%d] = sys_%d,"):format(i, i)
  end
  local out = idx("static handler_t table[] = {\n" .. table.concat(rows, "\n") .. "\n};\n", "c")
  has(out, { "static handler_t table[] [1-32]", "[SYS_1] = sys_1", "[SYS_8] = sys_8", "[22 more truncated]" })
  lacks(out, { "[SYS_9] = sys_9" })
end)

case("c_long_designated_member_is_cut", function()
  local out = idx("static struct ops t = {\n  .inner = { " .. string.rep(".a = 1, ", 20) .. "},\n};\n", "c")
  has(out, { "static struct ops t [1-3]", ".inner = { .a = 1,", "[truncated]" })
end)

case("c_variable_lists_every_declarator", function()
  has(idx("static unsigned int *uid_table, *guid_table;\n", "c"), { "static unsigned int *uid_table, *guid_table [1]" })
end)

case("c_mixed_declarators_keep_every_variable", function()
  local out = idx("static int fd = -1, verbose;\nint a = 1, b = 2;\n", "c")
  has(out, { "static int fd = -1, verbose [1]", "int a = 1, b = 2 [2]" })
end)
