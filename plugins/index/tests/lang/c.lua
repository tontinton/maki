-- C tests. Most cases here also exercise the C++ indexer to confirm shared
-- C-header constructs (typedefs, enums, includes, guards) work the same way
-- under both `c` and `cpp`. C++-specific syntax lives in cpp.lua.

local th = require("maki.test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local idx_with_meta = helpers.idx_with_meta
local has = helpers.has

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

case("c_declarators_keep_their_pointers", function()
  local src = [==[
static inline const char *name_of(int id);
char **split(const char *s, char sep) { return 0; }
int (*fp)(int);
void (*signal(int sig, void (*handler)(int)))(int);
typedef struct Node Node;
typedef union Value { int i; float f; } Value;
typedef int (*compare_fn)(const void *, const void *);
extern int counter;
#define MIN(a, b) ((a) < (b) ? (a) : (b))
char ***ppp_fn(int x);
]==]
  local out = idx(src, "c")
  has(out, {
    "char ***ppp_fn(int x) [10]",
    "char *name_of(int id) [1]",
    "char **split(const char *s, char sep) [2]",
    "int (*fp)(int) [3]",
    "void (*signal(int sig, void (*handler)(int)))(int) [4]",
    "typedef struct Node Node [5]",
    "typedef union Value Value [6]",
    "float f",
    "typedef int (*compare_fn)(const void *, const void *) [7]",
    "macros:",
    "MIN(a, b)",
  })
  helpers.lacks(out, { "counter" })
end)

case("c_declarations_inside_a_body_are_not_listed", function()
  local src = [==[
#ifndef GUARD_H
#if FEATURE
int guarded(void);
#endif
#endif

int helper(int x) {
    struct Local { int z; };
    int nested_decl(int);
    typedef int local_t;
    return x;
}
]==]
  local out = idx(src, "c")
  has(out, { "int guarded(void) [3]", "int helper(int x) [7-12]" })
  helpers.lacks(out, { "Local", "nested_decl", "local_t" })
end)
