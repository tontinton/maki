-- C++ tests. C-header cases shared between `c` and `cpp` live in c.lua.

local th = require("@maki/test_helpers")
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

case("cpp_nested_namespaces", function()
  local src = [==[
namespace outer {
namespace {
struct Deep {
    int y;
    void go();
};
}
#ifdef FEATURE
template <typename T>
class Box : public Base<T> {
    T value;
};
#endif
}
]==]
  has(idx(src, "cpp"), {
    "outer, (anonymous)",
    "struct Deep [3-6]",
    "int y [4]",
    "void go() [5]",
    "template<typename T> class Box : public Base<T> [9-12]",
    "T value [11]",
  })
end)

case("cpp_reference_and_pointer_returns", function()
  local src = [==[
Foo& Foo::operator=(const Foo& other) { return *this; }
Foo* make();
class Bar {
    const Foo& get() const { return foo; }
    operator bool() const { return true; }
};
]==]
  has(idx(src, "cpp"), {
    "Foo& Foo::operator=(const Foo& other) [1]",
    "Foo* make() [2]",
    "Foo& get() [4]",
    "operator bool() const [5]",
  })
end)
