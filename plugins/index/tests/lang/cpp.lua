-- C++ tests. C-header cases shared between `c` and `cpp` live in c.lua.

local th = require("maki.test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local has = helpers.has

case("cpp_all_sections", function()
  local src = [==[
#include <iostream>
#include "mylib.h"

using std::string;

#define MAX_BUF 1024

namespace utils {
    void helper(int x);
}

class Shape {
public:
    virtual double area() const = 0;
    void describe();
private:
    int id;
};

struct Point {
    double x;
    double y;
};

enum Color { Red, Green, Blue };

template<typename T>
T identity(T val) { return val; }

void process(const string& input) {}

typedef unsigned long ulong;
]==]
  local out = idx(src, "cpp")
  has(out, {
    "imports:",
    "iostream",
    "mylib.h",
    "std::string",
    "consts:",
    "MAX_BUF 1024",
    "mod:",
    "utils",
    "helper",
    "classes:",
    "Shape",
    "area",
    "describe",
    "types:",
    "Point",
    "enum Color",
    "Red",
    "fns:",
    "process",
    "template",
    "identity",
    "typedef unsigned long ulong",
  })
end)

case("cpp_templates_namespaces_and_members", function()
  local src = [==[
namespace outer {
namespace {
template<typename T, int N>
class Array : public Base<T> {
public:
    virtual T& at(int i) const = 0;
    int size() const noexcept { return N; }
private:
    T data[N];
};
}
int* make(int n);
}
void Shape::describe() noexcept {}
auto trailing(int x) -> int { return x; }
using Callback = void (*)(int);
]==]
  has(idx(src, "cpp"), {
    "outer, (anonymous)",
    "template<typename T, int N> class Array : public Base<T> [3-10]",
    "virtual T& at(int i) const = 0 [6]",
    "int size() const noexcept [7]",
    "T data[N]",
    "int* make(int n) [12]",
    "void Shape::describe() noexcept [14]",
    "auto trailing(int x) -> int [15]",
    "using Callback = void (*)(int) [16]",
  })
end)

case("cpp_function_pointer_member_is_a_field", function()
  local src = "class Hooks {\n  int (*on_read)(int);\n  int *lookup(int);\n};\n"
  local out = idx(src, "cpp")
  has(out, { "int (*on_read)(int)\n", "int *lookup(int) [3]" })
end)

case("cpp_declarations_inside_a_body_are_not_listed", function()
  local src = [==[
class Service {
    void process() {
        struct Local { int q; };
        int local_proto(int);
    }
};

void top_level() {
    class LocalClass { void hidden(); };
}
]==]
  local out = idx(src, "cpp")
  has(out, { "void process() [2-5]", "void top_level() [8-10]" })
  helpers.lacks(out, { "Local", "local_proto", "hidden" })
end)
