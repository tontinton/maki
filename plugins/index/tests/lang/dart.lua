local th = require("maki.test_helpers")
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
    "String name",
    "int age",
    "String greet()",
    "int get yearsUntil100",
    "set incrementAge(int years)",
    "fns:",
    "String topLevelGreet(String name)",
    "int get globalValue",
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
    "factory Shape.fromJson(Map json)",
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
    "T transform<R>(R input)",
    "Future<T> asyncMethod<T>()",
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
    "String foo() [1-3]",
    "int bar() [5-6]",
    "int plain() [9]",
  })
end)

case("dart_declarations_inside_a_body_are_not_listed", function()
  local src = [==[
class Service {
  void process() {
    void localHelper() {}
    var localValue = 1;
  }
}

void topLevel() {
  int nested(int x) => x;
}
]==]
  local out = idx(src, "dart")
  has(out, { "void process() [2-5]", "void topLevel() [8-10]" })
  helpers.lacks(out, { "localHelper", "localValue", "nested" })
end)

case("dart_extensions_enums_and_inheritance", function()
  local src = [==[
abstract class Person<T> extends Base<T> with Walker implements Comparable<T> {
  static const int maxAge = 120, minAge = 0;
  bool operator ==(Object other) => true;
  void describe();
}

extension on int {
  int twice() => this * 2;
}

extension type Meters(int value) implements int {}

enum Color { red('r'), green('g') }
]==]
  has(idx(src, "dart"), {
    "class Person<T> extends Base<T> with Walker implements Comparable<T> [1-5]",
    "int maxAge",
    "int minAge",
    "bool operator ==(Object other) [3]",
    "void describe() [4]",
    "extension on int [7-9]",
    "int twice() [8]",
    "extension type Meters(int value) implements int [11]",
    "enum Color [13]",
    "red, green",
  })
end)
