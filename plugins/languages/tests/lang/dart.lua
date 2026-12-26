local th = require("@maki/test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local idx_with_meta = helpers.idx_with_meta
local has = helpers.has

case("dart_class_with_methods", function()
  local src = [==[
class Person {
  String name;
  int age;

  Person(this.name, this.age);

  String greet() {
    return "Hello, $name";
  }

  int get yearsUntil100 => 100 - age;

  set incrementAge(int years) {
    age += years;
  }
}

String topLevelGreet(String name) {
  return "Hello, $name";
}

int get globalValue => 42;

set globalValue(int value) {
  // setter
}
]==]
  local out = idx(src, "dart")
  has(out, {
    "classes:",
    "class Person",
    "name String",
    "age int",
    "greet() String",
    "get yearsUntil100 int",
    "set incrementAge(int years)",
    "fns:",
    "topLevelGreet(String name) String",
    "get globalValue int",
    "set globalValue(int value)",
  })
end)

case("dart_class_methods_have_ranged_meta", function()
  local src = [==[
class Calculator {
  int add(int a, int b) {
    return a + b;
  }

  int subtract(int a, int b) {
    return a - b;
  }

  int multiply(int a, int b) {
    return a * b;
  }
}
]==]
  local text, meta = idx_with_meta(src, "dart")
  helpers.assert_ranged_meta(text, meta, { "add(int", "subtract(int", "multiply(int" })
end)

case("dart_named_constructors", function()
  local src = [==[
class Shape {
  Shape.unit();
  factory Shape.fromJson(Map json) => Shape._();
}
]==]
  local out = idx(src, "dart")
  has(out, {
    "classes:",
    "class Shape",
    "Shape.unit()",
    "Shape.fromJson(Map json)",
  })
end)

case("dart_generic_methods", function()
  local src = [==[
class A<T> {
  T transform<R>(R input) => input;
  Future<T> asyncMethod<T>() async => Future<T>.value();
}
]==]
  local out = idx(src, "dart")
  has(out, {
    "classes:",
    "class A<T>",
    "transform<R>(R input) T",
    "asyncMethod<T>() Future<T>",
  })
end)

case("dart_doc_comments_extend_the_range", function()
  local src = [==[
/// Line doc
/// second line
String foo() => "";

/** Block doc */
int bar() => 1;

// plain comment
int plain() => 2;
]==]
  local out = idx(src, "dart")
  has(out, {
    "foo() String [1-3]",
    "bar() int [5-6]",
    "plain() int [9]",
  })
end)

case("dart_extensions_enums_and_field_lists", function()
  local src = [==[
extension on int {
  int twice() => this * 2;
}

enum Slot<T> { first, second }

class Pair {
  static const int low = 1, high = 2;
  Pair.of(this.left) : right = 0;
  bool operator ==(Object other) => true;
}
]==]
  local out = idx(src, "dart")
  has(out, {
    "  extension _ [1-3]",
    "    twice() int [2]",
    "  enum Slot<T> [5]",
    "    low int [8]",
    "    high int [8]",
    "    Pair.of(this.left) [9]",
    "    bool operator ==(Object other) [10]",
  })
end)
